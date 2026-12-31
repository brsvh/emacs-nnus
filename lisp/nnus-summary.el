;;; nnus-summary.el --- Anchored virtual Summary view for nnus -*- lexical-binding: t; -*-

;; Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

;; This file is not part of GNU Emacs.

;; This file is free software: you can redistribute it and/or modify
;; it under the terms of the GNU General Public License as published
;; by the Free Software Foundation, either version 3 of the License,
;; or (at your option) any later version.

;; This file is distributed in the hope that it will be useful, but
;; WITHOUT ANY WARRANTY; without even the implied warranty of
;; MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
;; General Public License for more details.

;; You should have received a copy of the GNU General Public License
;; along with this file.  If not, see <https://www.gnu.org/licenses/>.

;;; Commentary:

;; Top-level entry point, article selection and reading orchestration,
;; ancestor/thread referral (`^', `A *'), daemon event handling,
;; keymaps, and `nnus-summary-mode' for `*nnus-summary*'.
;;
;; Delegates core state, modern declarative rendering, sticky 4-zone
;; `header-line-format', and 3-window viewport caching to
;; `nnus-summary-core'; marking, Process/Prefix, and catch-up commands
;; to `nnus-summary-marks'; and limiting, threading, sorting, saving,
;; Agent, and backend mail operations to `nnus-summary-ops'.

;;; Code:

(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'nnus-article)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-render)
(require 'nnus-summary-core)
(require 'nnus-summary-marks)
(require 'nnus-summary-ops)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)


(autoload 'nnus-agent-toggle-plugged "nnus-agent"
  "Toggle whether nnus is plugged or unplugged." t)
(autoload 'nnus-agent-mark-article "nnus-agent"
  "Mark articles as downloadable." t)
(autoload 'nnus-agent-unmark-article "nnus-agent"
  "Remove the downloadable mark from articles." t)
(autoload 'nnus-agent-toggle-mark "nnus-agent"
  "Toggle the downloadable mark on articles." t)
(autoload 'nnus-agent-catchup "nnus-agent"
  "Mark unhandled unread articles as read." t)
(autoload 'nnus-agent-summary-fetch-series "nnus-agent"
  "Fetch process-marked articles into local cache." t)
(autoload 'nnus-agent-summary-fetch-group "nnus-agent"
  "Fetch downloadable articles in this group." t)
(autoload 'nnus-agent-fetch-group "nnus-agent"
  "Fetch policy-eligible unfetched articles in this group." t)
(autoload 'nnus-summary-limit-to-bodies "nnus-search"
  "Limit Summary to articles whose indexed bodies match a query." t)
(autoload 'nnus-summary-limit-to-headers "nnus-search"
  "Limit Summary to articles whose indexed headers match a query." t)
(autoload 'nnus-summary-make-group-from-search "nnus-search"
  "Persist the active search view as a permanent search group." t)
(autoload 'nnus-warp-to-article "nnus-search"
  "Jump from a search Summary hit to its origin group." t)

(declare-function nnus-version "nnus" ())
(declare-function nnus-group-next-unread-group "nnus-group"
                  (&optional n))
(declare-function nnus-group-prev-unread-group "nnus-group"
                  (&optional n))
(declare-function nnus-group-select-group "nnus-group"
                  (&optional all))
(declare-function nnus-group-read-group "nnus-group"
                  (&optional all no-article))
(declare-function nnus-group-reload "nnus-group" (&optional keep-gid))

(defun nnus-summary--schedule-adopt-snap (buf view-id snap)
  "Schedule `nnus-summary-adopt-snap' off the IPC filter stack.
Only adopts SNAP if BUF is live and still bound to VIEW-ID."
  (when view-id
    (run-at-time
     0 nil
     (lambda ()
       (when (buffer-live-p buf)
         (with-current-buffer buf
           (when (and view-id
                      (eql nnus-summary-view view-id)
                      (= nnus-summary-total 0))
             (nnus-summary-adopt-snap snap nil))))))))

(defun nnus-summary-handle-event (topic payload)
  "Handle unsolicited `nnusd' TOPIC PAYLOAD for `*nnus-summary*'."
  (when-let* ((buf (get-buffer nnus-summary-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (pcase topic
          ("view.grew"
           (when (eql (plist-get payload :view) nnus-summary-view)
             (let ((next-snap (plist-get payload :snap_next))
                   (pending (or (plist-get payload :pending) 0)))
               (setq nnus-summary-snap-next next-snap
                     nnus-summary-pending-new
                     (+ nnus-summary-pending-new pending))
               (if (and (= nnus-summary-total 0)
                        (= nnus-summary-limit-depth 0))
                   (progn
                     (setq nnus-summary-status nil)
                     (nnus-summary--schedule-adopt-snap
                      buf nnus-summary-view next-snap))
                 (nnus-window-request-refresh buf)))))
          ("job.state"
           (when (and nnus-summary-sync-job
                      (eql (plist-get payload :job)
                           nnus-summary-sync-job))
             (let ((st (plist-get payload :state)))
               (cond
                ((equal st "done")
                 (setq nnus-summary-sync-job nil
                       nnus-summary-status nil)
                 (setf (nnus-summary-s-last-sync (nnus-summary-st))
                       (floor (float-time)))
                 (if (and (= nnus-summary-total 0)
                          (= nnus-summary-limit-depth 0)
                          nnus-summary-snap-next)
                     (nnus-summary--schedule-adopt-snap
                      buf nnus-summary-view nnus-summary-snap-next)
                   (when-let* ((vid nnus-summary-view))
                     (run-at-time
                      0 nil
                      (lambda ()
                        (when (buffer-live-p buf)
                          (with-current-buffer buf
                            (when (and vid
                                       (eql nnus-summary-view vid))
                              (nnus-summary-refresh-visible)
                              (nnus-summary-repaint-header)))))))))
                ((equal st "failed")
                 (let ((err (or (plist-get payload :error)
                                "sync failed")))
                   (setq nnus-summary-sync-job nil
                         nnus-summary-status
                         (format "sync error: %s" err))
                   (nnus-window-request-refresh buf)
                   (message "nnus: %s: %s"
                            nnus-summary-group-name err)))))))
          ("group.counts"
           (when-let* ((rows (plist-get payload :rows)))
             (seq-doseq (r rows)
               (when (eql (aref r 0) nnus-summary-gid)
                 (setq nnus-summary-unread (aref r 1))
                 (nnus-window-request-refresh buf)
                 (let* ((st (nnus-summary-st))
                        (sk (nnus-summary-s-server-kind st))
                        (wb (+ (or (nnus-summary-s-writeback-pending st) 0)
                               (or (nnus-summary-s-writeback-failed st) 0))))
                   (when (and nnus-summary-view
                              (or (> wb 0)
                                  (member sk '("imap" "maildir"))))
                     (when (timerp (nnus-summary-s-oplog-refresh-timer st))
                       (cancel-timer
                        (nnus-summary-s-oplog-refresh-timer st)))
                     (let ((vid nnus-summary-view))
                       (setf (nnus-summary-s-oplog-refresh-timer st)
                             (run-at-time
                              0.1 nil
                              (lambda ()
                                (when (buffer-live-p buf)
                                  (with-current-buffer buf
                                    (setf (nnus-summary-s-oplog-refresh-timer
                                           (nnus-summary-st))
                                          nil)
                                    (when (and vid
                                               (eql nnus-summary-view vid))
                                      (nnus-summary-refresh-visible)
                                      (nnus-summary-repaint-header))))))))))))))
          ("article.referred"
           (when (eql (plist-get payload :view) nnus-summary-view)
             (let ((job (plist-get payload :job))
                   (pending nnus-summary-refer-pending)
                   (vid nnus-summary-view))
               (if (and pending
                        (eql (plist-get pending :job) job))
                   (let ((mode (plist-get pending :mode))
                         (sel-p (plist-get pending :select-p)))
                     (plist-put pending :event payload)
                     (run-at-time
                      0 nil
                      (lambda ()
                        (when (buffer-live-p buf)
                          (with-current-buffer buf
                            (when (and (eql nnus-summary-view vid)
                                       nnus-summary-refer-pending
                                       (eql (plist-get
                                             nnus-summary-refer-pending
                                             :job)
                                            job))
                              (setq nnus-summary-refer-pending nil)
                              (nnus-summary--apply-refer-outcome
                               mode payload sel-p)))))))
                 (when-let* ((snap (plist-get payload :snap)))
                   (when (and vid
                              (integerp snap)
                              (not (eql snap nnus-summary-snap)))
                     (run-at-time
                      0 nil
                      (lambda ()
                        (when (buffer-live-p buf)
                          (with-current-buffer buf
                            (when (and vid
                                       (eql nnus-summary-view vid))
                              (nnus-summary-adopt-snap
                               snap t)))))))))))))))))

(defun nnus-summary--on-kill ()
  "Release timers, hooks, and daemon view handle when buffer dies."
  (setf (nnus-summary-s-open-seq (nnus-summary-st)) (1+ (nnus-summary-s-open-seq (nnus-summary-st)))
        (nnus-summary-s-search-seq (nnus-summary-st)) (1+ (nnus-summary-s-search-seq (nnus-summary-st)))
        (nnus-summary-s-view-op-seq (nnus-summary-st)) (1+ (nnus-summary-s-view-op-seq (nnus-summary-st))))
  (when (timerp (nnus-summary-s-resize-timer (nnus-summary-st)))
    (cancel-timer (nnus-summary-s-resize-timer (nnus-summary-st))))
  (setf (nnus-summary-s-resize-timer (nnus-summary-st)) nil)
  (when (timerp (nnus-summary-s-oplog-refresh-timer (nnus-summary-st)))
    (cancel-timer
     (nnus-summary-s-oplog-refresh-timer (nnus-summary-st))))
  (setf (nnus-summary-s-oplog-refresh-timer (nnus-summary-st)) nil)
  (remove-hook 'nnus-ipc-event-functions #'nnus-summary-handle-event)
  (nnus-summary-close-daemon-view nil)
  (run-hook-with-args 'nnus-summary-active-group-functions nil))

;;;; Public entry point for opening `*nnus-summary*'

(defun nnus-summary--apply-open-result
    (buf res mode sort all last return-to include-ticked
         include-dormant select-first anchor-aid screen-row on-ready)
  "Populate Summary buffer BUF from `view.open' response RES.
Applies view metadata (MODE, SORT, ALL, LAST, RETURN-TO,
INCLUDE-TICKED, INCLUDE-DORMANT), loads the initial slice anchored at
ANCHOR-AID / SCREEN-ROW or first-unread, optionally runs SELECT-FIRST,
and invokes ON-READY."
  (let* ((vh (plist-get res :view))
         (snap (plist-get res :snap))
         (gid (plist-get res :group_id))
         (gname (or (plist-get res :group) ""))
         (sname (or (plist-get res :server) ""))
         (total (or (plist-get res :total) 0))
         (unread (or (plist-get res :unread) 0))
         (unseen (or (plist-get res :unseen) 0))
         (eph (eq (plist-get res :ephemeral) t))
         (job (plist-get res :job))
         (sq (or (plist-get res :search_query) (plist-get res :query)))
         (sc (or (plist-get res :search_scope) (plist-get res :scope)))
         (spart (eq (plist-get res :partial) t))
         (sunidx (or (plist-get res :unindexed) 0))
         (strunc (eq (plist-get res :truncated) t))
         (slike (eq (plist-get res :like_fallback) t))
         (skind (or (plist-get res :server_kind)
                    (if (and (stringp sq) (not (string-empty-p sq)))
                        "search"
                      "nntp")))
         (gkind (plist-get res :group_kind))
         (ronly (eq (plist-get res :read_only) t))
         (lsync (plist-get res :last_sync)))
    (with-current-buffer buf
      (let ((st (nnus-summary-st)))
        (setf nnus-summary-view vh
              nnus-summary-snap snap
              nnus-summary-snap-next nil
              nnus-summary-pending-new 0
              nnus-summary-gid gid
              nnus-summary-group-name gname
              (nnus-summary-s-server-name st) sname
              (nnus-summary-s-server-kind st) skind
              (nnus-summary-s-group-kind st) gkind
              (nnus-summary-s-read-only st) ronly
              (nnus-summary-s-last-sync st) lsync
              nnus-summary-layout-mode (or mode 'threaded)
              nnus-summary-sort (or sort 'activity)
              (nnus-summary-s-all st) (and all t)
              (nnus-summary-s-last st) last
              (nnus-summary-s-ephemeral st) eph
              nnus-summary-return-to (or return-to 'group)
              nnus-summary-search-query sq
              (nnus-summary-s-search-scope st) sc
              (nnus-summary-s-search-partial st) spart
              (nnus-summary-s-search-unindexed st) sunidx
              (nnus-summary-s-search-truncated st) strunc
              (nnus-summary-s-search-like-fallback st) slike
              (nnus-summary-s-writeback-pending st) 0
              (nnus-summary-s-writeback-failed st) 0
              nnus-summary-origins nil
              (nnus-summary-s-thread-meta st) nil
              (nnus-summary-s-labels st) nil
              (nnus-summary-s-recipients st) nil
              (nnus-summary-s-revisions st) nil
              (nnus-summary-s-updated st) nil
              (nnus-summary-s-rsv st) nil
              (nnus-summary-s-row-spans st) []
              nnus-summary-total total
              nnus-summary-unread unread
              nnus-summary-unseen unseen
              nnus-summary-sync-job job
              nnus-summary-refer-pending nil
              nnus-summary-status
              (when job (format "syncing #%d..." job))
              nnus-summary-rows []
              (nnus-summary-s-guides st) []
              nnus-summary-start-index 0
              nnus-summary-anchor-aid nil
              nnus-summary-anchor-index 0
              (nnus-summary-s-window-cache st) nil
              (nnus-summary-s-row-cache-sig st) nil
              (nnus-summary-s-header-widget st) nil
              (nnus-summary-s-rows-widget st) nil
              (nnus-summary-s-footer-widget st) nil
              (nnus-summary-s-last-page-h st) nil
              (nnus-summary-s-include-ticked st) (and include-ticked t)
              (nnus-summary-s-include-dormant st)
              (and include-dormant t)
              nnus-summary-process-count 0
              nnus-summary-limit-depth 0
              (nnus-summary-s-limit-label st) ""
              nnus-summary-sort-label ""
              nnus-summary-current-article nil
              (nnus-summary-s-article-history st) nil
              (nnus-summary-s-last-search-regexp st) nil
              (nnus-summary-s-expanded-config st) nil
              (nnus-summary-s-closed st) nil))
      (run-hook-with-args 'nnus-summary-active-group-functions gid)
      (nnus-summary--load-initial-slice
       buf total gname job select-first anchor-aid screen-row)
      (when (functionp on-ready)
        (funcall on-ready buf)))))

(defun nnus-summary--load-initial-slice
    (buf total gname job select-first anchor-aid screen-row)
  "Load the initial viewport slice into BUF after `view.open'.
TOTAL, GNAME, and JOB come from the open reply; SELECT-FIRST,
ANCHOR-AID, and SCREEN-ROW control initial selection and placement."
  (if (> total 0)
      (let* ((page-h (nnus-summary-page-height))
             (slice
              (if anchor-aid
                  (nnus-summary-fetch-and-cache
                   :anchor anchor-aid
                   :before page-h
                   :after (* 2 page-h))
                (nnus-summary-fetch-and-cache
                 :at "first-unread"
                 :before page-h
                 :after (* 2 page-h))))
             (idx (plist-get slice :index))
             (row-off (or screen-row (/ page-h 4)))
             (start (max 0 (- idx row-off))))
        (nnus-summary-apply-slice slice start page-h idx)
        (when (and select-first nnus-summary-anchor-aid)
          (nnus-summary-select-article)))
    (nnus-summary-refresh-buffer buf)
    (when (and job (nnus-ipc-should-wait-p t t))
      (let ((w (nnus-ipc-wait-jobs
                job nil (format "Syncing %s" gname))))
        (when (and (eq (plist-get w :status) 'done)
                   nnus-summary-snap-next)
          (nnus-summary-adopt-snap nnus-summary-snap-next nil)
          (when (and select-first nnus-summary-anchor-aid)
            (nnus-summary-select-article)))))))

(defun nnus-summary--close-existing-buffer ()
  "Cancel pending searches and close any live daemon view in Summary."
  (when-let* ((old (get-buffer nnus-summary-buffer-name)))
    (when (buffer-live-p old)
      (with-current-buffer old
        (let ((st (nnus-summary-st)))
          (setf (nnus-summary-s-search-seq st)
                (1+ (nnus-summary-s-search-seq st))
                (nnus-summary-s-view-op-seq st)
                (1+ (nnus-summary-s-view-op-seq st))))
        (nnus-summary-close-daemon-view nil)))))

(defun nnus-summary--dispatch-open-async
    (method params gid group-name return-to status on-res fail-prefix)
  "Open `*nnus-summary*' immediately and dispatch async RPC METHOD.
PARAMS are sent to `nnusd'; GID, GROUP-NAME, RETURN-TO, and STATUS
initialize the pending placeholder banner.  ON-RES receives `(BUF RES)'
when the sequence still matches; FAIL-PREFIX labels errors."
  (let* ((buf (nnus-window-open-role
               'summary nnus-summary-buffer-name
               #'nnus-summary-mode #'nnus-summary-render nil))
         (seq nil))
    (with-current-buffer buf
      (let ((st (nnus-summary-st)))
        (setf (nnus-summary-s-open-seq st)
              (1+ (nnus-summary-s-open-seq st))
              seq (nnus-summary-s-open-seq st)
              nnus-summary-view nil
              nnus-summary-snap 0
              nnus-summary-snap-next nil
              nnus-summary-pending-new 0
              nnus-summary-gid gid
              nnus-summary-group-name group-name
              nnus-summary-return-to (or return-to 'group)
              nnus-summary-total 0
              nnus-summary-unread 0
              nnus-summary-unseen 0
              nnus-summary-rows []
              (nnus-summary-s-guides st) []
              (nnus-summary-s-window-cache st) nil
              (nnus-summary-s-row-cache-sig st) nil
              (nnus-summary-s-header-widget st) nil
              (nnus-summary-s-rows-widget st) nil
              (nnus-summary-s-footer-widget st) nil
              nnus-summary-status status
              (nnus-summary-s-closed st) nil))
      (nnus-summary-refresh-buffer buf))
    (nnus-ipc-call-async
     method params
     (lambda (res _blob)
       (if (and (buffer-live-p buf)
                (eql seq (nnus-summary-s-open-seq
                          (nnus-summary-st buf))))
           (funcall on-res buf res)
         (when-let* ((vh (plist-get res :view)))
           (when (and (integerp vh) (nnus-ipc-connected-p))
             (nnus-ipc-call-async
              "view.close"
              (list :view vh :merge_seen :false)
              #'ignore #'ignore)))))
     (lambda (err)
       (when (and (buffer-live-p buf)
                  (eql seq (nnus-summary-s-open-seq
                            (nnus-summary-st buf))))
         (let ((msg (or (plist-get err :msg)
                        (plist-get err :code)
                        fail-prefix)))
           (with-current-buffer buf
             (setq nnus-summary-status
                   (format "%s: %s" fail-prefix msg))
             (nnus-summary-refresh-buffer buf))
           (message "nnus: %s" msg)))))
    buf))

(defun nnus-summary--report-search-result (res)
  "Report search result counts or partial-index notices from RES."
  (let ((total (or (plist-get res :total) 0))
        (part (eq (plist-get res :partial) t))
        (unidx (or (plist-get res :unindexed) 0)))
    (cond
     ((and (= total 0) part (> unidx 0))
      (message "No search matches (partial: %d unindexed)" unidx))
     ((= total 0)
      (message "No articles matched search query"))
     ((and part (> unidx 0))
      (message
       "Search matched %d article%s (partial: %d unindexed)"
       total (if (= total 1) "" "s") unidx)))))

;;;###autoload
(cl-defun nnus-summary-open
    (&key group server server-id group-name
          all last ephemeral include-ticked include-dormant
          (mode nnus-summary-default-mode)
          (sort nnus-summary-default-sort)
          (return-to 'group)
          (auto-sync t)
          select-first anchor-aid screen-row on-ready sync)
  "Open `*nnus-summary*' for GROUP or (SERVER / SERVER-ID, GROUP-NAME).
ALL includes read articles; LAST limits to latest (+N) or oldest (-N)
articles; EPHEMERAL prevents updating `mark[seen]' on exit.
INCLUDE-TICKED and INCLUDE-DORMANT force inclusion of ticked or
dormant articles (`Y t' / `Y d').  MODE and SORT select layout and
ordering; RETURN-TO chooses `group' or `browse' on exit; AUTO-SYNC
controls on-demand sync for empty remote groups.  When SELECT-FIRST
is non-nil, automatically display the landing article.  ANCHOR-AID
and SCREEN-ROW restore a specific viewport anchor; ON-READY runs once
the view opens; SYNC forces a synchronous `view.open' RPC."
  (nnus-ipc-ensure-connection)
  (nnus-summary--close-existing-buffer)
  (let* ((eff-mode (or mode nnus-summary-default-mode 'threaded))
         (eff-sort (or sort nnus-summary-default-sort 'activity))
         (params (list :mode (symbol-name eff-mode)
                       :sort (symbol-name eff-sort)
                       :all (if all t :false)
                       :ephemeral (if ephemeral t :false)
                       :include_ticked (if include-ticked t :false)
                       :include_dormant (if include-dormant t :false)
                       :auto_sync (if auto-sync t :false)))
         (do-sync (or sync
                      (and (fboundp 'nnus-ipc-should-wait-p)
                           (nnus-ipc-should-wait-p t t))))
         (apply-fn
          (lambda (buf res)
            (nnus-summary--apply-open-result
             buf res eff-mode eff-sort all last return-to
             include-ticked include-dormant
             select-first anchor-aid screen-row on-ready))))
    (when group
      (setq params (plist-put params :group_id group)))
    (when server
      (setq params (plist-put params :server server)))
    (when server-id
      (setq params (plist-put params :server_id server-id)))
    (when group-name
      (setq params (plist-put params :group group-name)))
    (when last
      (setq params (plist-put params :last last)))
    (if do-sync
        (let* ((res (car (nnus-ipc-call "view.open" params)))
               (buf (nnus-window-open-role
                     'summary nnus-summary-buffer-name
                     #'nnus-summary-mode #'nnus-summary-render nil)))
          (with-current-buffer buf
            (let ((st (nnus-summary-st)))
              (setf (nnus-summary-s-open-seq st)
                    (1+ (nnus-summary-s-open-seq st)))))
          (funcall apply-fn buf res)
          buf)
      (let* ((prev (get-buffer nnus-summary-buffer-name))
             (prev-name (and (buffer-live-p prev)
                             (buffer-local-value
                              'nnus-summary-group-name prev)))
             (display-name
              (or group-name
                  (and (stringp prev-name)
                       (not (string-empty-p prev-name))
                       prev-name)
                  "")))
        (nnus-summary--dispatch-open-async
         "view.open" params
         (if (integerp group) group nil)
         display-name return-to "opening..." apply-fn "open failed")))))

;;;###autoload
(cl-defun nnus-summary-open-search
    (query &key (scope "all")
           (mode 'flat)
           (sort nnus-summary-default-sort)
           (return-to 'group)
           title (limit 10000) select-first sync)
  "Open an ephemeral search Summary buffer matching QUERY.
SCOPE is `\"all\"', `(:groups [GID ...])', or `(:server SID)'.
MODE and SORT select thread layout and ordering; RETURN-TO chooses
`group', `server', or `browse' on exit; TITLE overrides the buffer
header title; LIMIT caps returned hits; SELECT-FIRST opens the
landing article immediately.  When SYNC is nil and the wait policy
is non-blocking, opens `*nnus-summary*' immediately and applies
results asynchronously."
  (let ((trimmed (string-trim (or query ""))))
    (when (string-empty-p trimmed)
      (user-error "Search query must not be empty"))
    (nnus-ipc-ensure-connection)
    (nnus-summary--close-existing-buffer)
    (let ((params (list :q trimmed
                        :scope (or scope "all")
                        :mode (symbol-name (or mode 'threaded))
                        :sort (symbol-name (or sort 'activity))
                        :limit (max 1 (or limit 10000))))
          (do-sync (or sync
                       (and (fboundp 'nnus-ipc-should-wait-p)
                            (nnus-ipc-should-wait-p t t))))
          (apply-search
           (lambda (buf res)
             (nnus-summary--apply-open-result
              buf res mode sort t nil return-to nil nil
              select-first nil nil nil)
             (nnus-summary--report-search-result res))))
      (when (and (stringp title) (not (string-empty-p title)))
        (setq params (plist-put params :title title)))
      (if do-sync
          (let* ((res (car (nnus-ipc-call "search.query" params)))
                 (buf (nnus-window-open-role
                       'summary nnus-summary-buffer-name
                       #'nnus-summary-mode #'nnus-summary-render nil)))
            (with-current-buffer buf
              (let ((st (nnus-summary-st)))
                (setf (nnus-summary-s-open-seq st)
                      (1+ (nnus-summary-s-open-seq st)))))
            (funcall apply-search buf res)
            buf)
        (nnus-summary--dispatch-open-async
         "search.query" params nil
         (or title (format "search: %s" trimmed))
         return-to "searching..." apply-search "search failed")))))

(defun nnus-summary-page-down (&optional arg)
  "Scroll forward one screen in `*nnus-summary*' (or ARG articles).
With numeric prefix ARG, advance by ARG logical articles."
  (interactive "P")
  (when (> nnus-summary-total 0)
    (let* ((vis-n (nnus-summary-visible-count))
           (step (if arg
                     (prefix-numeric-value arg)
                   (max 1 (- vis-n next-screen-context-lines))))
           (target (min (1- nnus-summary-total)
                        (+ nnus-summary-anchor-index step)))
           (new-start (min (max 0 (- nnus-summary-total vis-n))
                           (+ nnus-summary-start-index step))))
      (nnus-summary-show-index target (max 0 (- target new-start))))))

(defun nnus-summary-page-up (&optional arg)
  "Scroll backward one screen in `*nnus-summary*' (or ARG articles).
With numeric prefix ARG, move backward by ARG logical articles."
  (interactive "P")
  (when (> nnus-summary-total 0)
    (let* ((vis-n (nnus-summary-visible-count))
           (step (if arg
                     (prefix-numeric-value arg)
                   (max 1 (- vis-n next-screen-context-lines))))
           (target (max 0 (- nnus-summary-anchor-index step)))
           (new-start (max 0 (- nnus-summary-start-index step))))
      (nnus-summary-show-index target (max 0 (- target new-start))))))

(defun nnus-summary-wheel-down ()
  "Scroll down three articles in `*nnus-summary*' on mouse wheel."
  (interactive)
  (nnus-summary-page-down 3))

(defun nnus-summary-wheel-up ()
  "Scroll up three articles in `*nnus-summary*' on mouse wheel."
  (interactive)
  (nnus-summary-page-up 3))

(defun nnus-summary-beginning-of-buffer ()
  "Jump to the first article in the Summary snapshot."
  (interactive)
  (when (> nnus-summary-total 0)
    (nnus-summary-show-index 0 0)))

(defun nnus-summary-end-of-buffer ()
  "Jump to the last article in the Summary snapshot."
  (interactive)
  (when (> nnus-summary-total 0)
    (let ((page-h (nnus-summary-page-height)))
      (nnus-summary-show-index
       (1- nnus-summary-total) (max 0 (1- page-h))))))

(defun nnus-summary-next-unread-subject (&optional n)
  "Move point to the Nth next unread subject without selecting it."
  (interactive "p")
  (nnus-summary-step-nav 1 "unread" (or n 1)))

(defun nnus-summary-prev-unread-subject (&optional n)
  "Move point to the Nth previous unread subject without selecting it."
  (interactive "p")
  (nnus-summary-step-nav -1 "unread" (or n 1)))

(defun nnus-summary-goto-subject (article)
  "Move point to ARTICLE (article number or `aid') in `*nnus-summary*'."
  (interactive "nArticle number (or negative for aid): ")
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((page-h (nnus-summary-page-height))
         (slice
          (if (< article 0)
              (nnus-summary-fetch-and-cache
               :anchor (- article)
               :before page-h
               :after (* 2 page-h))
            (condition-case nil
                (nnus-summary-fetch-and-cache
                 :artnum article
                 :before page-h
                 :after (* 2 page-h))
              (nnus-ipc-rpc-error
               (nnus-summary-fetch-and-cache
                :anchor article
                :before page-h
                :after (* 2 page-h))))))
         (idx (plist-get slice :index)))
    (when (plist-get slice :fallback)
      (user-error "Article %d is not in the current view" article))
    (nnus-summary-apply-slice
     slice (max 0 (- idx (/ page-h 3))) page-h idx)))

;;;; Display, rescan, reselect, help, and exit commands

(defun nnus-summary-recenter ()
  "Center the current article row inside the Summary window."
  (interactive)
  (when (> nnus-summary-total 0)
    (let ((mid (/ (nnus-summary-visible-count) 2)))
      (nnus-summary-show-index nnus-summary-anchor-index mid))))

(defun nnus-summary-expand-window (&optional arg)
  "Toggle `*nnus-summary*' taking up the full Emacs frame.
With prefix argument ARG, restore the split role layout."
  (interactive "P")
  (if (or arg (window-configuration-p (nnus-summary-s-expanded-config (nnus-summary-st))))
      (when (window-configuration-p (nnus-summary-s-expanded-config (nnus-summary-st)))
        (let ((cfg (nnus-summary-s-expanded-config (nnus-summary-st))))
          (setf (nnus-summary-s-expanded-config (nnus-summary-st)) nil)
          (set-window-configuration cfg)))
    (setf (nnus-summary-s-expanded-config (nnus-summary-st)) (current-window-configuration))
    (delete-other-windows))
  (nnus-summary-on-resize))

(defun nnus-summary-symbolic-argument (char)
  "Read symbolic prefix CHAR and execute the following Summary command."
  (interactive "cSymbolic argument: ")
  (let* ((nnus-summary-symbolic-arg char)
         (keys (read-key-sequence-vector
                (format "Symbolic (%c)- " char)))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (call-interactively cmd)))

(defun nnus-summary-describe-group (&optional refresh)
  "Describe the current newsgroup in the echo area.
With prefix argument REFRESH, dispatch a non-blocking background
`LIST NEWSGROUPS' job and display the result when it completes."
  (interactive "P")
  (unless nnus-summary-gid
    (user-error "No active group in summary"))
  (let* ((gid nnus-summary-gid)
         (name nnus-summary-group-name)
         (res (car (nnus-ipc-call
                    "group.describe"
                    (list :groups (vector gid)
                          :refresh (if refresh t :false)))))
         (rows (plist-get res :rows))
         (jobs (plist-get res :jobs))
         (skipped (plist-get res :refresh_skipped))
         (desc (and (vectorp rows)
                    (> (length rows) 0)
                    (aref (aref rows 0) 1)))
         (has-jobs (and (vectorp jobs) (> (length jobs) 0))))
    (when (and has-jobs
               (nnus-ipc-should-wait-p
                (and refresh t) (null desc)))
      (let ((wait (nnus-ipc-wait-jobs
                   jobs nil (format "Describing %s" name))))
        (when (eq (plist-get wait :status) 'done)
          (let* ((fresh (car (nnus-ipc-call
                              "group.describe"
                              (list :groups (vector gid)
                                    :refresh :false))))
                 (frows (plist-get fresh :rows)))
            (when (and (vectorp frows) (> (length frows) 0))
              (setq desc (aref (aref frows 0) 1)
                    has-jobs nil))))))
    (cond
     (has-jobs
      (message "%s: %s (refreshing in background...)"
               name (or desc "(fetching...)")))
     ((equal skipped "cold_auth")
      (message "%s: %s (cached; C-u to refresh)"
               name (or desc "(no description)")))
     ((and (stringp desc) (not (string-empty-p desc)))
      (message "%s: %s" name desc))
     (t
      (message "%s: no description available" name)))))

(defun nnus-summary-describe-briefly ()
  "Display a brief summary of `*nnus-summary*' keybindings."
  (interactive)
  (message "%s"
           (concat
            "C-n/C-p scroll, M-n/M-p unread, G g goto, "
            "M-g rescan, C-x C-s reselect, = expand, "
            "q exit, Q quit-no-update, Z N/P next/prev group")))

(defun nnus-summary-prepare ()
  "Regenerate the current Summary snapshot without losing position."
  (interactive)
  (cond
   ((and nnus-summary-search-query
         (or (null nnus-summary-gid) (= nnus-summary-gid 0)))
    (nnus-summary-open-search nnus-summary-search-query
                              :scope (nnus-summary-s-search-scope (nnus-summary-st))
                              :mode nnus-summary-layout-mode
                              :sort nnus-summary-sort
                              :return-to nnus-summary-return-to
                              :title nnus-summary-group-name))
   ((not nnus-summary-gid)
    (user-error "No active summary group"))
   (t
    (let ((anchor nnus-summary-anchor-aid)
          (screen-row (max 0 (- nnus-summary-anchor-index
                                nnus-summary-start-index)))
          (gid nnus-summary-gid)
          (all (nnus-summary-s-all (nnus-summary-st)))
          (last (nnus-summary-s-last (nnus-summary-st)))
          (eph (nnus-summary-s-ephemeral (nnus-summary-st)))
          (mode nnus-summary-layout-mode)
          (sort nnus-summary-sort)
          (ret nnus-summary-return-to))
      (nnus-summary-open :group gid
                         :all all
                         :last last
                         :ephemeral eph
                         :mode mode
                         :sort sort
                         :return-to ret
                         :auto-sync nil
                         :anchor-aid anchor
                         :screen-row screen-row)))))

(defun nnus-summary-reselect-current-group (&optional all)
  "Exit and reselect the current newsgroup.
With prefix argument ALL, include read articles or prompt per
`nnus-summary-large-group-threshold'."
  (interactive "P")
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let* ((gid nnus-summary-gid)
         (gname nnus-summary-group-name)
         (eph (nnus-summary-s-ephemeral (nnus-summary-st)))
         (ret nnus-summary-return-to)
         (sel (if all
                  (nnus-summary-resolve-selection
                   gname nnus-summary-unread 0
                   nnus-summary-total all eph)
                (list :all (nnus-summary-s-all (nnus-summary-st))
                      :last (nnus-summary-s-last (nnus-summary-st))))))
    (when sel
      (nnus-summary-close-daemon-view t)
      (nnus-summary-open :group gid
                         :all (plist-get sel :all)
                         :last (plist-get sel :last)
                         :ephemeral eph
                         :mode nnus-summary-layout-mode
                         :return-to ret))))

(defun nnus-summary-rescan-group (&optional all)
  "Adopt any pending `+N new' snapshot and rescan group from server.
Starts a non-blocking background `sync.now' job for the current
group and adopts new rows when `view.grew' arrives.  With prefix
argument ALL, reopen the group with read articles included."
  (interactive "P")
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (if all
      (nnus-summary-reselect-current-group all)
    (when nnus-summary-snap-next
      (nnus-summary-adopt-snap nnus-summary-snap-next t))
    (let* ((res (car (nnus-ipc-call
                      "sync.now"
                      (list :groups (vector nnus-summary-gid)))))
           (job (plist-get res :job)))
      (setq nnus-summary-sync-job job
            nnus-summary-status
            (when job (format "rescanning #%d..." job)))
      (nnus-window-request-refresh (current-buffer) 0.01)
      (when (and job
                 (nnus-ipc-should-wait-p t (= nnus-summary-total 0)))
        (let ((w (nnus-ipc-wait-jobs
                  job nil (format "Rescanning %s"
                                  nnus-summary-group-name))))
          (when (and (eq (plist-get w :status) 'done)
                     nnus-summary-snap-next)
            (nnus-summary-adopt-snap nnus-summary-snap-next t))))
      (message "Rescanning %s (job #%s)"
               nnus-summary-group-name (or job "-")))))

(defun nnus-summary-save-newsrc ()
  "Confirm durable state persistence in `nnusd'."
  (interactive)
  (message "All nnus group and mark state is durably persisted"))

(defun nnus-summary--exit-internal (merge-seen)
  "Close Summary view, optionally running MERGE-SEEN, and restore view."
  (setf (nnus-summary-s-open-seq (nnus-summary-st)) (1+ (nnus-summary-s-open-seq (nnus-summary-st)))
        (nnus-summary-s-search-seq (nnus-summary-st)) (1+ (nnus-summary-s-search-seq (nnus-summary-st))))
  (let ((ret nnus-summary-return-to)
        (exp-cfg (nnus-summary-s-expanded-config (nnus-summary-st)))
        (buf (current-buffer)))
    (when (fboundp 'nnus-article-close)
      (nnus-article-close))
    (nnus-summary-close-daemon-view merge-seen)
    (when (window-configuration-p exp-cfg)
      (setf (nnus-summary-s-expanded-config (nnus-summary-st)) nil)
      (set-window-configuration exp-cfg))
    (let ((swin (nnus-window-find-role 'summary))
          (target-win (or (nnus-window-find-role ret)
                          (nnus-window-find-role 'group)
                          (nnus-window-find-role 'server)
                          (nnus-window-find-role 'browse)))
          (ret-buf (or (and (eq ret 'browse)
                            (get-buffer "*nnus-browse*"))
                       (and (eq ret 'server)
                            (get-buffer "*nnus-server*"))
                       (get-buffer "*nnus-group*"))))
      (cond
       ((and (window-live-p swin)
             (window-live-p target-win)
             (not (eq swin target-win))
             (> (length (window-list nil 'no-minibuf)) 1))
        (delete-window swin)
        (select-window target-win))
       ((and (window-live-p swin) (buffer-live-p ret-buf))
        (nnus-window-assign swin ret ret-buf)
        (select-window swin))
       ((window-live-p target-win)
        (select-window target-win))))
    (when (buffer-live-p buf)
      (kill-buffer buf))
    (when (and merge-seen
               (eq ret 'group)
               (fboundp 'nnus-group-reload))
      (when-let* ((gbuf (get-buffer "*nnus-group*")))
        (when (buffer-live-p gbuf)
          (with-current-buffer gbuf
            (ignore-errors (nnus-group-reload))))))))

(defun nnus-summary-exit ()
  "Exit `*nnus-summary*', merging seen marks and returning to group list."
  (interactive)
  (nnus-summary--exit-internal t))

(defun nnus-summary-exit-no-update ()
  "Exit `*nnus-summary*' without updating `mark[seen]'."
  (interactive)
  (nnus-summary--exit-internal nil))

(defun nnus-summary-next-group ()
  "Exit the current group and enter the next unread group."
  (interactive)
  (nnus-summary--exit-internal t)
  (when-let* ((gbuf (get-buffer "*nnus-group*")))
    (when (buffer-live-p gbuf)
      (pop-to-buffer gbuf)
      (condition-case nil
          (progn
            (nnus-group-next-unread-group 1)
            (nnus-group-select-group))
        (user-error
         (message "No more unread groups"))))))

(defun nnus-summary-prev-group ()
  "Exit the current group and enter the previous unread group."
  (interactive)
  (nnus-summary--exit-internal t)
  (when-let* ((gbuf (get-buffer "*nnus-group*")))
    (when (buffer-live-p gbuf)
      (pop-to-buffer gbuf)
      (condition-case nil
          (progn
            (nnus-group-prev-unread-group 1)
            (nnus-group-select-group))
        (user-error
         (message "No previous unread group"))))))

(defun nnus-summary--apply-article-selection (aid res)
  "Sync Summary row and unread counts after `article.get' RES for AID."
  (let ((new-unread (plist-get res :unread))
        (new-mflags (plist-get res :mflags))
        (fetched (eq (plist-get res :fetched_remote) t)))
    (when (integerp new-unread)
      (setq nnus-summary-unread new-unread)
      (unless (nnus-summary-repaint-header)
        (nnus-window-request-refresh (current-buffer) 0.05)))
    (cond
     ((integerp new-mflags)
      (nnus-summary-apply-local-mflags
       (vector aid) (lambda (_old) new-mflags)))
     (fetched
      (nnus-summary-apply-local-mflags
       (vector aid)
       (lambda (old) (logior old nnus-mflag-fetched)))))))

(defun nnus-summary--record-article-history (aid &optional no-history)
  "Record transition to AID and repaint active reading bar indicators.
When NO-HISTORY is non-nil, update current article without pushing."
  (nnus-summary-set-active-article aid no-history))

(defun nnus-summary--article-window (&optional ensure)
  "Return the live `*nnus-article*' window, opening one if ENSURE."
  (let* ((abuf (and (boundp 'nnus-article-buffer-name)
                    (get-buffer nnus-article-buffer-name)))
         (awin (and (buffer-live-p abuf)
                    (get-buffer-window abuf t))))
    (cond
     ((window-live-p awin) awin)
     (ensure
      (when (and (not (buffer-live-p abuf))
                 (nnus-summary-aid-at-point))
        (nnus-summary-select-article))
      (setq abuf (and (boundp 'nnus-article-buffer-name)
                      (get-buffer nnus-article-buffer-name)))
      (and (buffer-live-p abuf)
           (or (get-buffer-window abuf t)
               (let ((sw (selected-window))
                     (w (nnus-window-display-in-role abuf nil)))
                 (when (window-live-p sw)
                   (select-window sw))
                 w))))
     (t nil))))

(defun nnus-summary--article-showing-current-p ()
  "Return non-nil if `*nnus-article*' has loaded the row at point."
  (let ((aid (nnus-summary-aid-at-point))
        (awin (nnus-summary--article-window nil)))
    (and aid
         (window-live-p awin)
         (eql aid (nnus-article-current-aid))
         (nnus-article-ready-p))))

(defun nnus-summary-select-article
    (&optional all-headers force raw charset no-history sync on-ready)
  "Select and display the article on the current Summary line.
ALL-HEADERS selects `'all' or `'standard' headers; FORCE redisplays
even when already shown; RAW requests raw RFC 5322 source; CHARSET
overrides MIME charset decoding; NO-HISTORY skips history push; SYNC
forces synchronous fetch; ON-READY runs when article display finishes."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary-set-active-article aid)
    (let* ((row (nnus-summary-row-at-point))
           (mflags (if row (nnus-summary-row-mflags row) 0))
           (fetched-p (/= (logand mflags nnus-mflag-fetched)
                          0))
           (subj (and row (nnus-summary-row-subject row)))
           (already (and (not force)
                         (not raw)
                         (null all-headers)
                         (null charset)
                         (nnus-summary--article-showing-current-p))))
      (if already
          (when-let* ((abuf (get-buffer nnus-article-buffer-name)))
            (when (and (functionp on-ready)
                       (nnus-article-ready-p abuf))
              (funcall on-ready abuf)))
        (nnus-summary--record-article-history aid no-history)
        (nnus-article-display
         (current-buffer) aid
         :select (not force)
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers all-headers
         :raw raw
         :charset charset
         :fetched-p fetched-p
         :sync sync
         :subject subj
         :on-ready on-ready))
      aid)))

(defun nnus-summary--select-step (dir pred count &optional local-unread)
  "Move via PRED in DIR by COUNT and select the landing article.
When LOCAL-UNREAD is non-nil and COUNT is 1, scan visible viewport
rows first for zero-RPC hot-cache cruise."
  (let ((found nil))
    (when (and local-unread (= (abs (or count 1)) 1)
               (> (length nnus-summary-rows) 0))
      (let* ((step (if (< (or count 1) 0) (- dir) dir))
             (n (length nnus-summary-rows))
             (rel (- nnus-summary-anchor-index
                     nnus-summary-start-index))
             (i (+ rel step)))
        (while (and (>= i 0) (< i n) (not found))
          (let ((r (aref nnus-summary-rows i)))
            (when (/= (logand (nnus-summary-row-mflags r)
                              nnus-mflag-unread)
                      0)
              (setq found (+ nnus-summary-start-index i))))
          (setq i (+ i step)))
        (when found
          (nnus-summary-goto-index found))))
    (let ((aid (if found
                   (nnus-summary-aid-at-point)
                 (nnus-summary-step-nav dir pred (or count 1)))))
      (when aid
        (nnus-summary-select-article)
        aid))))

(defun nnus-summary-next-unread-article (&optional n)
  "Select the Nth next unread article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step 1 "unread" (or n 1) t))

(defun nnus-summary-prev-unread-article (&optional n)
  "Select the Nth previous unread article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step -1 "unread" (or n 1) t))

(defun nnus-summary-next-article (&optional n)
  "Select the Nth next article in `*nnus-summary*'."
  (interactive "p")
  (let ((step (or n 1)))
    (if (= step 0)
        (nnus-summary-select-article)
      (let ((prev nnus-summary-anchor-index))
        (nnus-summary-next-line step)
        (if (eql prev nnus-summary-anchor-index)
            (message "No more articles")
          (nnus-summary-select-article))))))

(defun nnus-summary-prev-article (&optional n)
  "Select the Nth previous article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary-next-article (- (or n 1))))

(defun nnus-summary-first-unread-article ()
  "Select the first unread article in `*nnus-summary*'."
  (interactive)
  (let ((aid (nnus-summary-step-nav 1 "first-unread" 1)))
    (when aid
      (nnus-summary-select-article)
      aid)))

(defun nnus-summary-best-unread-article ()
  "Select the highest-scoring unread article in `*nnus-summary*'."
  (interactive)
  (let ((aid (nnus-summary-step-nav 1 "best" 1)))
    (when aid
      (nnus-summary-select-article)
      aid)))

(defun nnus-summary-next-unseen-article (&optional n)
  "Select the Nth next unseen article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step 1 "unseen" (or n 1)))

(defun nnus-summary-prev-unseen-article (&optional n)
  "Select the Nth previous unseen article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step -1 "unseen" (or n 1)))

(defun nnus-summary-next-same-subject (&optional n)
  "Select the Nth next article sharing the current subject."
  (interactive "p")
  (nnus-summary--select-step 1 "subject" (or n 1)))

(defun nnus-summary-prev-same-subject (&optional n)
  "Select the Nth previous article sharing the current subject."
  (interactive "p")
  (nnus-summary--select-step -1 "subject" (or n 1)))

(defun nnus-summary--goto-aid (aid)
  "Move Summary point to AID and return non-nil when found."
  (or (nnus-summary-goto-aid-in-buffer aid)
      (let* ((page-h (nnus-summary-page-height))
             (slice (nnus-summary-fetch-and-cache
                     :anchor aid
                     :before page-h
                     :after (* 2 page-h)))
             (idx (plist-get slice :index)))
        (unless (plist-get slice :fallback)
          (nnus-summary-apply-slice
           slice (max 0 (- idx (/ page-h 3))) page-h idx)
          t))))

(defun nnus-summary-goto-article (article &optional all-headers)
  "Jump to ARTICLE (number, negative `aid', or Message-ID) and display.
With prefix argument ALL-HEADERS, show all RFC 5322 headers."
  (interactive
   (list (read-string "Article number or Message-ID: ")
         current-prefix-arg))
  (let ((spec (string-trim (if (stringp article)
                               article
                             (format "%s" article)))))
    (when (string-empty-p spec)
      (user-error "Article specification must not be empty"))
    (if (string-match-p "\\`-?[0-9]+\\'" spec)
        (progn
          (nnus-summary-goto-subject (string-to-number spec))
          (nnus-summary-select-article
           (if all-headers 'all nil) t))
      (nnus-summary-refer-article spec))))

;;;; Ancestor, references, thread, and Message-ID referral

(defun nnus-summary--unhex-message-id (str)
  "Decode `%XX' hex escapes in STR when no `@' sign is present."
  (if (string-match-p "@" str)
      str
    (replace-regexp-in-string
     "%\\([0-9A-Fa-f][0-9A-Fa-f]\\)"
     (lambda (m)
       (char-to-string (string-to-number (match-string 1 m) 16)))
     str t t)))

(defun nnus-summary--normalize-message-id (message-id)
  "Normalize MESSAGE-ID into bracketed `<id>' form or signal an error."
  (let* ((raw (string-trim (or message-id "")))
         (no-scheme (if (string-match "\\`[Nn][Ee][Ww][Ss]:" raw)
                        (substring raw (match-end 0))
                      raw))
         (unhex (nnus-summary--unhex-message-id no-scheme))
         (bare (string-trim unhex "[ \t\r\n<]+" "[ \t\r\n>]+")))
    (when (or (string-empty-p bare)
              (string-match-p "[ \t\r\n]" bare))
      (user-error "Invalid Message-ID: %s" (or message-id "")))
    (concat "<" bare ">")))

(defun nnus-summary--adopt-snap-at-aid (next-snap target-aid)
  "Adopt NEXT-SNAP and jump directly to TARGET-AID in one slice fetch."
  (let ((page-h (nnus-summary-page-height)))
    (setf nnus-summary-snap next-snap
          nnus-summary-snap-next nil
          nnus-summary-pending-new 0
          (nnus-summary-s-window-cache (nnus-summary-st)) nil
          (nnus-summary-s-rows-widget (nnus-summary-st)) nil
          (nnus-summary-s-footer-widget (nnus-summary-st)) nil)
    (let* ((slice (nnus-summary-fetch-and-cache
                   :anchor target-aid
                   :before page-h
                   :after (* 2 page-h)))
           (idx (plist-get slice :index))
           (start (max 0 (- idx (/ page-h 3)))))
      (nnus-summary-apply-slice slice start page-h idx)
      (not (plist-get slice :fallback)))))

(defun nnus-summary--clear-refer-status ()
  "Clear any active `referring' header status badge."
  (when (and nnus-summary-status
             (string-prefix-p "referring #" nnus-summary-status))
    (setq nnus-summary-status nil)
    (unless (nnus-summary-repaint-header)
      (nnus-window-request-refresh (current-buffer)))))

(defun nnus-summary--apply-refer-outcome (mode payload select-p)
  "Apply `article.refer' PAYLOAD for MODE in the active Summary buffer.
When SELECT-P is non-nil, jump to `:target_article_id' and display it."
  (nnus-summary--clear-refer-status)
  (let ((err (plist-get payload :error))
        (snap (plist-get payload :snap))
        (aids (or (plist-get payload :article_ids) []))
        (target (plist-get payload :target_article_id))
        (referred (or (plist-get payload :referred) 0))
        (absent (or (plist-get payload :marked_absent) 0))
        (skipped (or (plist-get payload :skipped_cooldown) 0))
        (trunc (eq (plist-get payload :truncated) t))
        (rem-abs (eq (plist-get payload :remote_absent) t)))
    (cond
     (err
      (message "Referral failed: %s" err)
      nil)
     (t
      (when (and (integerp snap)
                 (not (eql snap nnus-summary-snap)))
        (if (and select-p (integerp target))
            (nnus-summary--adopt-snap-at-aid snap target)
          (nnus-summary-adopt-snap snap t)))
      (if select-p
          (cond
           ((integerp target)
            (when (nnus-summary--goto-aid target)
              (nnus-summary-select-article))
            (when rem-abs
              (message
               "Referred article %d (older ancestor unavailable)"
               target))
            target)
           ((or rem-abs (> (+ absent skipped) 0))
            (message "Article unavailable on server (430)")
            nil)
           (t
            (message "%s" (if (equal mode "parent")
                              "No parent article"
                            "No such article"))
            nil))
        (let* ((count (length aids))
               (missing (+ absent skipped))
               (extra
                (concat
                 (if (> referred 0)
                     (format ", %d fetched" referred)
                   "")
                 (if (> missing 0)
                     (format ", %d unavailable" missing)
                   "")
                 (if trunc ", truncated" ""))))
          (cond
           ((and (equal mode "references") (= count 0) (> missing 0))
            (message "Referenced articles unavailable on server (430)"))
           ((and (equal mode "references") (= count 0))
            (message "No referenced articles"))
           ((equal mode "references")
            (message "Referred %d referenced article%s%s"
                     count (if (= count 1) "" "s") extra))
           (t
            (message "Referred thread (%d article%s%s)"
                     count (if (= count 1) "" "s") extra)))
          aids))))))

(defun nnus-summary--run-refer (mode params select-p label)
  "Invoke `article.refer' for MODE with PARAMS without blocking Emacs.
SELECT-P requests jumping to and displaying `:target_article_id'.
LABEL describes the operation in status messages."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((res (car (nnus-ipc-call "article.refer" params))))
    (if (eq (plist-get res :done) t)
        (nnus-summary--apply-refer-outcome mode res select-p)
      (let ((job (plist-get res :job))
            (vid nnus-summary-view))
        (setq nnus-summary-refer-pending
              (list :job job :view vid :mode mode
                    :select-p select-p :event nil)
              nnus-summary-status
              (format "referring #%d..." job))
        (unless (nnus-summary-repaint-header)
          (nnus-window-request-refresh (current-buffer)))
        (if (nnus-ipc-should-wait-p t nil)
            (progn
              (nnus-ipc-wait-jobs job nil label)
              (when (and nnus-summary-refer-pending
                         (eql (plist-get nnus-summary-refer-pending
                                         :job)
                              job)
                         (plist-get nnus-summary-refer-pending :event))
                (let ((ev (plist-get nnus-summary-refer-pending
                                     :event)))
                  (setq nnus-summary-refer-pending nil)
                  (nnus-summary--apply-refer-outcome
                   mode ev select-p))))
          (message "%s (job #%d)..." label job)
          job)))))

;;;###autoload
(defun nnus-summary-refer-parent-article (&optional n)
  "Refer and select the parent of the current article (`^', `A ^').
With positive numeric argument N, refer parent N times.  With
negative numeric argument -N, jump directly to the |N|-th ancestor."
  (interactive "p")
  (let ((aid (nnus-summary-aid-at-point))
        (depth (if (or (null n) (= n 0)) 1 n)))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "parent"
     (list :mode "parent"
           :article_id aid
           :depth depth
           :view nnus-summary-view)
     t "Referring parent article")))

;;;###autoload
(defun nnus-summary-refer-references ()
  "Fetch all articles listed in the current article's References (`A R')."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "references"
     (list :mode "references"
           :article_id aid
           :view nnus-summary-view)
     nil "Referring referenced articles")))

;;;###autoload
(defun nnus-summary-refer-thread (&optional limit)
  "Fetch all articles in the current thread (`A T').
Numeric prefix LIMIT overrides `nnus-summary-refer-thread-limit'.  A
non-numeric prefix argument (`C-u A T') toggles server-wide
cross-group lookup relative to `nnus-summary-refer-thread-use-search'."
  (interactive "P")
  (let* ((aid (nnus-summary-aid-at-point))
         (toggle-p (and limit (not (numberp limit))))
         (server-wide (if toggle-p
                          (not nnus-summary-refer-thread-use-search)
                        nnus-summary-refer-thread-use-search))
         (eff-limit
          (cond
           ((numberp limit) (max 1 limit))
           ((integerp nnus-summary-refer-thread-limit)
            (max 1 nnus-summary-refer-thread-limit))
           (t 50000))))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "thread"
     (list :mode "thread"
           :article_id aid
           :limit eff-limit
           :server_wide (if server-wide t :false)
           :view nnus-summary-view)
     nil "Referring thread")))

;;;###autoload
(defun nnus-summary-refer-article (message-id)
  "Fetch and select the article identified by MESSAGE-ID (`M-^')."
  (interactive "sMessage-ID: ")
  (let ((mid (nnus-summary--normalize-message-id message-id)))
    (nnus-summary--run-refer
     "mid"
     (list :mode "mid"
           :mid mid
           :view nnus-summary-view)
     t (format "Referring %s" mid))))

(defun nnus-summary-goto-last-article ()
  "Jump to and display the previously selected article."
  (interactive)
  (let ((prev (pop (nnus-summary-s-article-history (nnus-summary-st)))))
    (unless prev
      (user-error "No previous article in history"))
    (unless (nnus-summary--goto-aid prev)
      (user-error "Previous article %d is not in current view" prev))
    (nnus-summary-select-article)))

(defun nnus-summary-pop-article (&optional n)
  "Pop N articles off reading history and display the target article."
  (interactive "p")
  (let ((count (max 1 (or n 1)))
        (target nil))
    (dotimes (_ count)
      (when (nnus-summary-s-article-history (nnus-summary-st))
        (setq target (pop (nnus-summary-s-article-history (nnus-summary-st))))))
    (unless target
      (user-error "Article history is empty"))
    (unless (nnus-summary--goto-aid target)
      (user-error "History article %d is not in current view" target))
    (nnus-summary-select-article nil nil nil nil t)))

(defun nnus-summary-kill-same-subject-and-select (&optional unmark)
  "Mark articles with the same subject as read and select next unread.
With positive UNMARK, clear marks; with negative UNMARK, tick them."
  (interactive "P")
  (nnus-summary-kill-same-subject unmark)
  (when (and (null unmark) (nnus-summary-aid-at-point))
    (nnus-summary-select-article)))

(defun nnus-summary-next-page (&optional lines circular stop)
  "Show next page of the selected article, or select the next unread.
If the current Summary line is not yet displayed, select it first.
Optional numeric LINES scrolls that many lines instead of a page.
CIRCULAR wraps to the start of the article; STOP halts at end."
  (interactive "P")
  (unless (nnus-summary-aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t))
          (at-end nil))
      (when (window-live-p awin)
        (with-selected-window awin
          (if (pos-visible-in-window-p (point-max))
              (setq at-end t)
            (condition-case nil
                (if lines
                    (scroll-up (prefix-numeric-value lines))
                  (scroll-up-command))
              (end-of-buffer (setq at-end t))))))
      (when at-end
        (cond
         (stop
          (message "End of message"))
         (circular
          (nnus-summary-beginning-of-article))
         ((or lines
              (eq nnus-summary-end-of-article-action 'stop))
          (message "End of message"))
         ((or (eq nnus-summary-end-of-article-action 'next-article)
              (eq nnus-summary-goto-unread 'never))
          (nnus-summary-next-article 1))
         (t
          (nnus-summary-next-unread-article 1)))))))

(defun nnus-summary-prev-page (&optional lines move)
  "Show previous page of the selected article (or scroll LINES down).
When MOVE is non-nil and at the start of the article, select previous
unread article."
  (interactive "P")
  (unless (nnus-summary-aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t))
          (at-top nil))
      (when (window-live-p awin)
        (with-selected-window awin
          (if (pos-visible-in-window-p (point-min))
              (setq at-top t)
            (condition-case nil
                (if lines
                    (scroll-down (prefix-numeric-value lines))
                  (scroll-down-command))
              (beginning-of-buffer (setq at-top t))))))
      (when at-top
        (if move
            (nnus-summary-prev-unread-article 1)
          (message "Beginning of message"))))))

(defun nnus-summary-scroll-up (lines)
  "Scroll the current article up LINES lines (default 1).
If no article is selected, select the current Summary article first."
  (interactive "p")
  (unless (nnus-summary-aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t)))
      (when (window-live-p awin)
        (with-selected-window awin
          (condition-case nil
              (scroll-up (or lines 1))
            (end-of-buffer (message "End of message"))))))))

(defun nnus-summary-scroll-down (lines)
  "Scroll the current article down LINES lines (default 1)."
  (interactive "p")
  (nnus-summary-scroll-up (- (or lines 1))))

(defun nnus-summary-beginning-of-article ()
  "Scroll the displayed article to its beginning."
  (interactive)
  (let ((awin (nnus-summary--article-window t)))
    (when (window-live-p awin)
      (with-selected-window awin
        (goto-char (point-min))
        (set-window-start awin (point-min))))))

(defun nnus-summary-end-of-article ()
  "Scroll the displayed article to its end."
  (interactive)
  (let ((awin (nnus-summary--article-window t)))
    (when (window-live-p awin)
      (with-selected-window awin
        (goto-char (point-max))
        (recenter -1)))))

(defun nnus-summary-show-article (&optional arg)
  "Force redisplay of the current article in `*nnus-article*'.
Resets any transient washing toggles.  With numeric prefix ARG,
prompt for a charset override.  With a single prefix argument,
display all headers without folding; with a double prefix argument,
display raw RFC 5322 source."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary-set-active-article aid)
    (let* ((row (nnus-summary-row-at-point))
           (mflags (if row (nnus-summary-row-mflags row) 0))
           (fetched-p (/= (logand mflags nnus-mflag-fetched)
                          0)))
      (cond
       ((integerp arg)
        (let ((cs (nnus-mime-read-charset "Charset override: ")))
          (nnus-article-display
           (current-buffer) aid
           :select nil
           :view nnus-summary-view
           :group nnus-summary-gid
           :charset cs
           :reset-wash t
           :fetched-p fetched-p)))
       ((and (consp arg) (>= (car arg) 16))
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers 'all
         :raw t
         :reset-wash t
         :fetched-p fetched-p))
       (arg
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers 'all
         :quote-fold :false
         :reset-wash t
         :fetched-p fetched-p))
       (t
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers (if nnus-article-verbose-headers 'all 'standard)
         :reset-wash t
         :fetched-p fetched-p))))))

(defun nnus-summary-toggle-header (&optional arg)
  "Toggle between standard and full RFC 5322 headers in Article.
Positive ARG forces full headers; negative ARG forces standard."
  (interactive "P")
  (let* ((cur (nnus-article-headers-mode))
         (next (cond
                ((and (integerp arg) (> arg 0)) 'all)
                ((and (integerp arg) (< arg 0)) 'standard)
                ((eq cur 'all) 'standard)
                (t 'all))))
    (nnus-article-apply-headers-mode next)
    (message "Article headers: %s" next)))

(defun nnus-summary-verbose-headers (&optional arg)
  "Toggle permanent full RFC 5322 header display (`W v').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let ((next (cond
               ((null arg) (not nnus-article-verbose-headers))
               ((eq arg '-) nil)
               ((and (integerp arg) (<= arg 0)) nil)
               (t t))))
    (setq nnus-article-verbose-headers next)
    (when (or (nnus-summary-aid-at-point)
              (get-buffer nnus-article-buffer-name))
      (nnus-article-apply-headers-mode (if next 'all 'standard)))
    (message "Permanent verbose headers: %s" (if next "on" "off"))
    next))

(defun nnus-summary-caesar-message (&optional arg)
  "Rotate the current article with a Caesar cipher.
Defaults to ROT13; optional numeric prefix ARG sets the shift."
  (interactive "P")
  (nnus-article-apply-caesar arg))

(defun nnus-summary-idna-message (&optional arg)
  "Toggle decoding IDNA (`xn--') domains in current article (`W i').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool :idna "IDNA decode" arg))

(defun nnus-summary-morse-message (&optional arg)
  "Toggle decoding Morse code in the current article (`W m').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool :morse "Morse decode" arg))

(defun nnus-summary-stop-page-breaking (&optional arg)
  "Toggle removing form-feed page breaks (`W l').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :stop_page_break "Stop page breaking" arg))

(defun nnus-summary-select-article-buffer ()
  "Display the current article and select the `*nnus-article*' window."
  (interactive)
  (unless (nnus-summary--article-showing-current-p)
    (nnus-summary-select-article))
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (select-window awin)))

(defun nnus-summary-isearch-article (&optional regexp-p)
  "Run incremental forward search inside `*nnus-article*'.
With prefix argument REGEXP-P, use `isearch-forward-regexp'."
  (interactive "P")
  (nnus-summary-select-article-buffer)
  (if regexp-p
      (isearch-forward-regexp)
    (isearch-forward)))

(defun nnus-summary--reply-matches-regexp-p (res blob regexp)
  "Return non-nil when `article.get' RES and BLOB match REGEXP."
  (let ((hit nil))
    (seq-doseq (hdr (or (plist-get res :headers) []))
      (when (and (not hit)
                 (vectorp hdr)
                 (>= (length hdr) 2)
                 (or (string-match-p regexp (aref hdr 0))
                     (string-match-p regexp (aref hdr 1))))
        (setq hit t)))
    (unless hit
      (seq-doseq (part (or (plist-get res :parts) []))
        (unless hit
          (let ((kind (plist-get part :kind))
                (file (plist-get part :file))
                (slice (plist-get part :blob)))
            (unless (member kind '("image" "attachment"))
              (let ((txt
                     (cond
                      ((and (stringp file) (file-readable-p file))
                       (with-temp-buffer
                         (let ((coding-system-for-read 'utf-8-unix))
                           (insert-file-contents file))
                         (buffer-substring-no-properties
                          (point-min) (point-max))))
                      ((and (vectorp slice) (= (length slice) 2))
                       (let ((off (aref slice 0))
                             (len (aref slice 1)))
                         (if (<= (+ off len) (string-bytes blob))
                             (decode-coding-string
                              (substring blob off (+ off len))
                              'utf-8-unix)
                           "")))
                      (t ""))))
                (when (string-match-p regexp txt)
                  (setq hit t))))))))
    hit))

(defun nnus-summary--article-matches-regexp-p (aid regexp)
  "Return non-nil when article AID headers or text match REGEXP."
  (condition-case nil
      (let ((reply (nnus-ipc-call
                    "article.get"
                    (list :article_id aid
                          :headers "all"
                          :select :false
                          :fetch t))))
        (nnus-summary--reply-matches-regexp-p
         (car reply) (cdr reply) regexp))
    (nnus-ipc-rpc-error nil)))

(defun nnus-summary--finish-search-hit (found-idx regexp)
  "Jump to FOUND-IDX, display article, and recenter REGEXP match."
  (setq nnus-summary-status nil)
  (unless (nnus-summary-goto-index found-idx)
    (nnus-summary-show-index
     found-idx (/ (nnus-summary-page-height) 3)))
  (nnus-summary-select-article nil t nil nil nil t)
  (when-let* ((awin (nnus-summary--article-window nil)))
    (with-selected-window awin
      (goto-char (point-min))
      (when (re-search-forward regexp nil t)
        (goto-char (match-beginning 0))
        (recenter))))
  (message "Matched %s at row %d" regexp (1+ found-idx)))

(defun nnus-summary--search-step-async
    (buf seq regexp dir idx total slice-start slice-rows)
  "Continue chained async article search in BUF for REGEXP at IDX.
Walks in direction DIR across TOTAL articles using SLICE-START and
SLICE-ROWS, aborting cleanly when BUF dies or SEQ no longer matches
the buffer's active search sequence counter."
  (when (and (buffer-live-p buf)
             (eql seq (nnus-summary-s-search-seq (nnus-summary-st buf))))
    (with-current-buffer buf
      (cond
       ((or (< idx 0) (>= idx total) (null nnus-summary-view))
        (setq nnus-summary-status nil)
        (nnus-window-request-refresh buf 0.01)
        (message "No %s article matching %s"
                 (if (< dir 0) "previous" "next") regexp))
       ((not (and (>= idx slice-start)
                  (< idx (+ slice-start (length slice-rows)))))
        (let* ((before (if (< dir 0) 48 0))
               (after (if (> dir 0) 48 0))
               (params (list :view nnus-summary-view
                             :snap nnus-summary-snap
                             :prev_index idx
                             :before before
                             :after after)))
          (when nnus-summary-anchor-aid
            (setq params (plist-put params :anchor
                                    nnus-summary-anchor-aid)))
          (nnus-ipc-call-async
           "view.window" params
           (lambda (sl _blob)
             (nnus-summary--search-step-async
              buf seq regexp dir idx total
              (or (plist-get sl :start_index) 0)
              (or (plist-get sl :rows) [])))
           (lambda (_err)
             (when (and (buffer-live-p buf)
                        (eql seq (nnus-summary-s-search-seq (nnus-summary-st buf))))
               (with-current-buffer buf
                 (setq nnus-summary-status nil)
                 (nnus-window-request-refresh buf 0.01)
                 (message "Article search stopped")))))))
       (t
        (let* ((rel (- idx slice-start))
               (aid (and (>= rel 0)
                         (< rel (length slice-rows))
                         (nnus-summary-row-aid
                          (aref slice-rows rel)))))
          (if (not aid)
              (nnus-summary--search-step-async
               buf seq regexp dir (+ idx dir) total
               slice-start slice-rows)
            (setq nnus-summary-status
                  (format "searching %d/%d..." (1+ idx) total))
            (nnus-window-request-refresh buf 0.05)
            (nnus-ipc-call-async
             "article.get"
             (list :article_id aid
                   :headers "all"
                   :select :false
                   :fetch t)
             (lambda (res blob)
               (when (and (buffer-live-p buf)
                          (eql seq (nnus-summary-s-search-seq (nnus-summary-st buf))))
                 (with-current-buffer buf
                   (if (nnus-summary--reply-matches-regexp-p
                        res blob regexp)
                       (nnus-summary--finish-search-hit idx regexp)
                     (nnus-summary--search-step-async
                      buf seq regexp dir (+ idx dir) total
                      slice-start slice-rows)))))
             (lambda (_err)
               (nnus-summary--search-step-async
                buf seq regexp dir (+ idx dir) total
                slice-start slice-rows))))))))))

(defun nnus-summary-search-article-forward (regexp &optional backward)
  "Search forward across Summary articles for REGEXP and select match.
When BACKWARD is non-nil, search backward instead."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Search articles backward (regexp): "
            "Search articles forward (regexp): ")
          nil nil (nnus-summary-s-last-search-regexp (nnus-summary-st)))
         current-prefix-arg))
  (when (string-empty-p regexp)
    (user-error "Search regexp must not be empty"))
  (setf (nnus-summary-s-last-search-regexp (nnus-summary-st)) regexp
        (nnus-summary-s-search-seq (nnus-summary-st)) (1+ (nnus-summary-s-search-seq (nnus-summary-st))))
  (let* ((dir (if backward -1 1))
         (total nnus-summary-total)
         (cur (or (nnus-summary-index-at-point)
                  nnus-summary-anchor-index))
         (idx (+ cur dir))
         (sync-p (and (fboundp 'nnus-ipc-should-wait-p)
                      (nnus-ipc-should-wait-p t nil))))
    (if (not sync-p)
        (progn
          (nnus-summary--search-step-async
           (current-buffer) (nnus-summary-s-search-seq (nnus-summary-st)) regexp dir idx
           total nnus-summary-start-index nnus-summary-rows)
          (message "Searching articles %s for %s..."
                   (if backward "backward" "forward") regexp))
      (let ((found-idx nil)
            (slice-start -1)
            (slice-rows []))
        (with-local-quit
          (while (and (>= idx 0) (< idx total) (not found-idx))
            (unless (and (>= idx slice-start)
                         (< idx (+ slice-start (length slice-rows))))
              (let* ((before (if (< dir 0) 48 0))
                     (after (if (> dir 0) 48 0))
                     (sl (nnus-summary-fetch-and-cache
                          :anchor nnus-summary-anchor-aid
                          :prev-index idx
                          :before before
                          :after after)))
                (setq slice-start (or (plist-get sl :start_index) 0)
                      slice-rows (or (plist-get sl :rows) []))))
            (let ((rel (- idx slice-start)))
              (when (and (>= rel 0) (< rel (length slice-rows)))
                (let ((aid (nnus-summary-row-aid
                            (aref slice-rows rel))))
                  (when (nnus-summary--article-matches-regexp-p
                         aid regexp)
                    (setq found-idx idx)))))
            (setq idx (+ idx dir))))
        (if found-idx
            (nnus-summary--finish-search-hit found-idx regexp)
          (message "No %s article matching %s"
                   (if backward "previous" "next") regexp))))))

(defun nnus-summary-search-article-backward (regexp)
  "Search backward across Summary articles for REGEXP."
  (interactive
   (list (read-string "Search articles backward (regexp): "
                      nil nil (nnus-summary-s-last-search-regexp (nnus-summary-st)))))
  (nnus-summary-search-article-forward regexp t))

(defun nnus-summary-repeat-search-article-forward ()
  "Repeat the previous forward article regexp search."
  (interactive)
  (unless (nnus-summary-s-last-search-regexp (nnus-summary-st))
    (user-error "No previous article search"))
  (nnus-summary-search-article-forward
   (nnus-summary-s-last-search-regexp (nnus-summary-st)) nil))

(defun nnus-summary-repeat-search-article-backward ()
  "Repeat the previous backward article regexp search."
  (interactive)
  (unless (nnus-summary-s-last-search-regexp (nnus-summary-st))
    (user-error "No previous article search"))
  (nnus-summary-search-article-forward
   (nnus-summary-s-last-search-regexp (nnus-summary-st)) t))

(defun nnus-summary--pick-and-browse-url (secondary)
  "Collect URLs in `*nnus-article*' and open the chosen one.
With SECONDARY non-nil, use `browse-url-secondary-browser-function'."
  (let ((urls (nnus-article-collect-urls)))
    (if (null urls)
        (message "No URLs found in current article")
      (let ((url (if (= (length urls) 1)
                     (car urls)
                   (completing-read "Browse URL: " urls nil t nil nil
                                    (car urls)))))
        (if secondary
            (funcall browse-url-secondary-browser-function url)
          (browse-url url))))))

(defun nnus-summary-browse-url (&optional secondary)
  "Scan the displayed article for URLs and browse the chosen link.
With prefix argument SECONDARY, open with
`browse-url-secondary-browser-function'."
  (interactive "P")
  (if (nnus-summary--article-showing-current-p)
      (nnus-summary--pick-and-browse-url secondary)
    (nnus-summary-select-article
     nil nil nil nil nil nil
     (lambda (_buf)
       (nnus-summary--pick-and-browse-url secondary)))))

(defun nnus-summary-toggle-display-buttonized ()
  "Toggle clickable URL and fold buttons in `*nnus-article*'."
  (interactive)
  (setq nnus-article-display-buttonized
        (not nnus-article-display-buttonized))
  (nnus-article-set-buttonize-body nnus-article-display-buttonized)
  (message "Article buttonizing %s"
           (if nnus-article-display-buttonized "enabled" "disabled")))

(defun nnus-summary-button-forward (&optional n)
  "Move point in `*nnus-article*' to the Nth next button."
  (interactive "p")
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (with-selected-window awin
      (forward-button (or n 1) t))))

(defun nnus-summary-button-backward (&optional n)
  "Move point in `*nnus-article*' to the Nth previous button."
  (interactive "p")
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (with-selected-window awin
      (backward-button (or n 1) t))))

(defun nnus-mouse-pick-article (event)
  "Select the Summary article clicked by mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (select-window win)
      (when (integerp pos)
        (goto-char pos)
        (beginning-of-line)
        (let ((aid (nnus-summary-aid-at-point))
              (idx (nnus-summary-index-at-point)))
          (when aid
            (setq nnus-summary-anchor-aid aid
                  nnus-summary-anchor-index (or idx 0))
            (when (integerp idx)
              (nnus-summary-goto-index idx))
            (nnus-summary-select-article)))))))

;;;; Keymap and major mode

(defvar-keymap nnus-summary-wash-empty-map
  :doc "Sub-keymap for whitespace and empty-line washing (`W E *')."
  "w" #'nnus-article-remove-leading-whitespace
  "e" #'nnus-article-strip-trailing-space
  "s" #'nnus-article-strip-leading-space
  "A" #'nnus-article-strip-all-blank-lines
  "a" #'nnus-article-strip-blank-lines
  "m" #'nnus-article-strip-multiple-blank-lines
  "l" #'nnus-article-strip-leading-blank-lines
  "t" #'nnus-article-remove-trailing-blank-lines)

(defvar-keymap nnus-summary-wash-time-map
  :doc "Sub-keymap for Date header formatting washes (`W T *')."
  "s" #'nnus-article-date-user
  "i" #'nnus-article-date-iso8601
  "o" #'nnus-article-date-original
  "e" #'nnus-article-date-lapsed
  "p" #'nnus-article-date-english
  "l" #'nnus-article-date-local
  "u" #'nnus-article-date-ut
  "z" #'nnus-article-date-ut)

(defvar-keymap nnus-summary-wash-mime-map
  :doc "Sub-keymap for MIME decoding washes (`W M *')."
  "b" #'nnus-article-view-part
  "v" #'nnus-article-view-all-parts
  "h" #'nnus-article-buttonize-attachments-in-header
  "c" #'nnus-article-decode-charset
  "w" #'nnus-article-decode-mime-words)

(defvar-keymap nnus-summary-wash-display-map
  :doc "Sub-keymap for display, font, image, and emoji washes (`W D *')."
  "F" #'nnus-article-toggle-fonts
  "W" #'nnus-article-show-images
  "D" #'nnus-article-remove-images
  "e" #'nnus-article-emojize-symbols)

(defvar-keymap nnus-summary-wash-header-fold-map
  :doc "Sub-keymap for header folding washes (`W G *')."
  "n" #'nnus-article-fold-newsgroups
  "u" #'nnus-article-unfold-headers
  "f" #'nnus-article-fold-headers)

(defvar-keymap nnus-summary-wash-highlight-map
  :doc "Sub-keymap for article highlight toggles (`W H *')."
  "s" #'nnus-article-highlight-signature
  "c" #'nnus-article-highlight-citation
  "h" #'nnus-article-highlight-headers
  "a" #'nnus-article-highlight)

(defvar-keymap nnus-summary-wash-hide-map
  :doc "Sub-keymap for hiding citations, signatures, and gruft (`W W *')."
  "C-c" #'nnus-article-hide-citation-maybe
  "P" #'nnus-article-hide-pem
  "B" #'nnus-article-strip-banner
  "l" #'nnus-article-hide-list-identifiers
  "C" #'nnus-article-hide-citation-in-followups
  "c" #'nnus-article-hide-citation
  "s" #'nnus-article-hide-signature
  "b" #'nnus-article-hide-boring-headers
  "h" #'nnus-article-hide-headers
  "a" #'nnus-article-hide)

(defvar-keymap nnus-summary-wash-deuglify-map
  :doc "Sub-keymap for Outlook deuglification washes (`W Y *')."
  "f" #'nnus-article-outlook-deuglify
  "c" #'nnus-article-outlook-rearrange-citation
  "a" #'nnus-article-outlook-repair-attribution
  "u" #'nnus-article-outlook-unwrap-lines)

(defvar-keymap nnus-summary-wash-map
  :doc "Prefix keymap for declarative article washing (`W *')."
  "E" nnus-summary-wash-empty-map
  "T" nnus-summary-wash-time-map
  "M" nnus-summary-wash-mime-map
  "D" nnus-summary-wash-display-map
  "G" nnus-summary-wash-header-fold-map
  "H" nnus-summary-wash-highlight-map
  "W" nnus-summary-wash-hide-map
  "Y" nnus-summary-wash-deuglify-map
  "t" #'nnus-summary-toggle-header
  "i" #'nnus-summary-idna-message
  "U" #'nnus-article-treat-non-ascii
  "d" #'nnus-article-treat-smartquotes
  "a" #'nnus-article-strip-headers-in-body
  "v" #'nnus-summary-verbose-headers
  "m" #'nnus-summary-morse-message
  "r" #'nnus-summary-caesar-message
  "l" #'nnus-summary-stop-page-breaking
  "h" #'nnus-article-wash-html
  "A" #'nnus-article-treat-ansi-sequences
  "Z" #'nnus-article-decode-hz
  "6" #'nnus-article-de-base64-unreadable
  "q" #'nnus-article-de-quoted-unreadable
  "c" #'nnus-article-remove-cr
  "C" #'nnus-article-capitalize-sentences
  "L" #'nnus-article-toggle-truncate-lines
  "Q" #'nnus-article-fill-long-lines
  "w" #'nnus-article-fill-cited-article
  "e" #'nnus-article-emphasize
  "o" #'nnus-article-treat-overstrike
  "B" #'nnus-article-add-buttons-to-head
  "b" #'nnus-article-add-buttons)

(defvar-keymap nnus-summary-mime-map
  :doc "Prefix keymap for MIME part commands (`K *')."
  "b" #'nnus-summary-display-buttonized
  "v" #'nnus-article-view-part
  "j" #'nnus-article-jump-to-part
  "o" #'nnus-article-save-part
  "O" #'nnus-article-save-part-and-strip
  "c" #'nnus-article-copy-part
  "i" #'nnus-article-inline-part
  "e" #'nnus-article-view-part-externally
  "t" #'nnus-article-view-part-as-type
  "C" #'nnus-article-view-part-as-charset
  "|" #'nnus-article-pipe-part
  "H" #'nnus-article-browse-html-article
  "m" #'nnus-summary-repair-multipart)

(defvar-keymap nnus-summary-save-map
  :doc "Prefix keymap for article saving and piping (`O *')."
  "o" #'nnus-summary-save-article
  "m" #'nnus-summary-save-article-mail
  "f" #'nnus-summary-save-article-file
  "F" #'nnus-summary-write-article-file
  "b" #'nnus-summary-save-article-body-file
  "B" #'nnus-summary-write-article-body-file
  "p" #'nnus-summary-pipe-output)

(defvar-keymap nnus-summary-extract-map
  :doc "Prefix keymap for MIME part batch extraction (`X *')."
  "m" #'nnus-summary-save-parts)

(defvar-keymap nnus-summary-limit-map
  :doc "Prefix keymap for Summary limit stack (`/' family)."
  "/" #'nnus-summary-limit-to-subject
  "s" #'nnus-summary-limit-to-subject
  "a" #'nnus-summary-limit-to-author
  "A" #'nnus-summary-limit-to-address
  "R" #'nnus-summary-limit-to-recipient
  "x" #'nnus-summary-limit-to-extra
  "b" #'nnus-summary-limit-to-bodies
  "h" #'nnus-summary-limit-to-headers
  "u" #'nnus-summary-limit-to-unread
  "m" #'nnus-summary-limit-to-marks
  "M" #'nnus-summary-limit-exclude-marks
  "t" #'nnus-summary-limit-to-age
  "n" #'nnus-summary-limit-to-articles
  "." #'nnus-summary-limit-to-unseen
  "r" #'nnus-summary-limit-to-replied
  "S" #'nnus-summary-limit-to-singletons
  "d" #'nnus-summary-limit-exclude-dormant
  "D" #'nnus-summary-limit-include-dormant
  "c" #'nnus-summary-limit-exclude-childless-dormant
  "T" #'nnus-summary-limit-include-thread
  "p" #'nnus-summary-limit-to-display-predicate
  "C" #'nnus-summary-limit-mark-excluded-as-read
  "o" #'nnus-summary-insert-old-articles
  "N" #'nnus-summary-insert-new-articles
  "*" #'nnus-summary-limit-include-cached
  "w" #'nnus-summary-pop-limit)

(defvar-keymap nnus-summary-thread-map
  :doc "Prefix keymap for Summary thread commands (`T *')."
  "#" #'nnus-summary-mark-thread
  "M-#" #'nnus-summary-unmark-thread
  "h" #'nnus-summary-hide-thread
  "s" #'nnus-summary-show-thread
  "H" #'nnus-summary-hide-all-threads
  "S" #'nnus-summary-show-all-threads
  "T" #'nnus-summary-toggle-threads
  "k" #'nnus-summary-kill-thread
  "E" #'nnus-summary-expire-thread
  "t" #'nnus-summary-rethread-current
  "n" #'nnus-summary-next-thread
  "p" #'nnus-summary-prev-thread
  "u" #'nnus-summary-up-thread
  "d" #'nnus-summary-down-thread
  "o" #'nnus-summary-top-thread)

(defvar-keymap nnus-summary-backend-map
  :doc "Prefix keymap for Summary backend commands (`B *')."
  "m" #'nnus-summary-move-article
  "c" #'nnus-summary-copy-article
  "B" #'nnus-summary-crosspost-article
  "DEL" #'nnus-summary-delete-article
  "<delete>" #'nnus-summary-delete-article
  "<backspace>" #'nnus-summary-delete-article
  "i" #'nnus-summary-import-article
  "I" #'nnus-summary-create-article
  "e" #'nnus-summary-expire-articles
  "C-M-e" #'nnus-summary-expire-articles-now)

(defvar-keymap nnus-summary-agent-map
  :doc "Prefix keymap for Summary Agent commands (`J *')."
  "#" #'nnus-agent-mark-article
  "M-#" #'nnus-agent-unmark-article
  "c" #'nnus-agent-catchup
  "s" #'nnus-agent-summary-fetch-series
  "u" #'nnus-agent-summary-fetch-group
  "S" #'nnus-agent-fetch-group
  "j" #'nnus-agent-toggle-plugged)

(defvar-keymap nnus-summary-sort-recent-map
  :doc "Sub-keymap for most-recent and marks sorting."
  "C-n" #'nnus-summary-sort-by-most-recent-number
  "C-d" #'nnus-summary-sort-by-most-recent-date
  "RET" #'nnus-summary-sort-by-marks)

(defvar-keymap nnus-summary-sort-map
  :doc "Prefix keymap for Summary sorting commands."
  "C-n" #'nnus-summary-sort-by-number
  "C-d" #'nnus-summary-sort-by-date
  "C-a" #'nnus-summary-sort-by-author
  "C-t" #'nnus-summary-sort-by-recipient
  "C-s" #'nnus-summary-sort-by-subject
  "C-l" #'nnus-summary-sort-by-lines
  "C-c" #'nnus-summary-sort-by-chars
  "C-u" #'nnus-summary-sort-by-newsgroups
  "C-x" #'nnus-summary-sort-by-extra
  "C-r" #'nnus-summary-sort-by-random
  "C-o" #'nnus-summary-sort-by-original
  "RET" nnus-summary-sort-recent-map)

(defvar-keymap nnus-summary-mode-map
  :doc "Keymap for `nnus-summary-mode'."
  "<remap> <self-insert-command>" #'undefined
  "<follow-link>" 'mouse-face
  ;; Numeric and symbolic prefix arguments.
  "0" #'digit-argument
  "1" #'digit-argument
  "2" #'digit-argument
  "3" #'digit-argument
  "4" #'digit-argument
  "5" #'digit-argument
  "6" #'digit-argument
  "7" #'digit-argument
  "8" #'digit-argument
  "9" #'digit-argument
  "-" #'negative-argument
  "M-i" #'nnus-summary-symbolic-argument
  ;; Anchored virtual scrolling.
  "<remap> <next-line>" #'nnus-summary-next-line
  "<remap> <previous-line>" #'nnus-summary-previous-line
  "<remap> <scroll-up-command>" #'nnus-summary-page-down
  "<remap> <scroll-down-command>" #'nnus-summary-page-up
  "<remap> <beginning-of-buffer>" #'nnus-summary-beginning-of-buffer
  "<remap> <end-of-buffer>" #'nnus-summary-end-of-buffer
  "<wheel-down>" #'nnus-summary-wheel-down
  "<wheel-up>" #'nnus-summary-wheel-up
  ;; Article selection, paging, scrolling, headers, search, and links.
  "SPC" #'nnus-summary-next-page
  "A n" #'nnus-summary-next-page
  "A SPC" #'nnus-summary-next-page
  "DEL" #'nnus-summary-prev-page
  "<delete>" #'nnus-summary-prev-page
  "S-SPC" #'nnus-summary-prev-page
  "A p" #'nnus-summary-prev-page
  "A DEL" #'nnus-summary-prev-page
  "A S-SPC" #'nnus-summary-prev-page
  "A <delete>" #'nnus-summary-prev-page
  "RET" #'nnus-summary-scroll-up
  "A RET" #'nnus-summary-scroll-up
  "M-RET" #'nnus-summary-scroll-down
  "A M-RET" #'nnus-summary-scroll-down
  "<" #'nnus-summary-beginning-of-article
  "A b" #'nnus-summary-beginning-of-article
  "A <" #'nnus-summary-beginning-of-article
  ">" #'nnus-summary-end-of-article
  "A e" #'nnus-summary-end-of-article
  "A >" #'nnus-summary-end-of-article
  "g" #'nnus-summary-show-article
  "A g" #'nnus-summary-show-article
  "t" #'nnus-summary-toggle-header
  "W" nnus-summary-wash-map
  "K" nnus-summary-mime-map
  "O" nnus-summary-save-map
  "X" nnus-summary-extract-map
  "/" nnus-summary-limit-map
  "x" #'nnus-summary-limit-to-unread
  "b" #'nnus-article-view-part
  "o" #'nnus-summary-save-article
  "C-o" #'nnus-summary-save-article-mail
  "|" #'nnus-summary-pipe-output
  "C-c C-r" #'nnus-summary-caesar-message
  "h" #'nnus-summary-select-article-buffer
  "s" #'nnus-summary-isearch-article
  "A s" #'nnus-summary-isearch-article
  "M-s M-s" #'nnus-summary-search-article-forward
  "M-s M-r" #'nnus-summary-search-article-backward
  "M-r" #'nnus-summary-search-article-backward
  "M-S" #'nnus-summary-repeat-search-article-forward
  "M-R" #'nnus-summary-repeat-search-article-backward
  "w" #'nnus-summary-browse-url
  "A w" #'nnus-summary-browse-url
  "M-t" #'nnus-summary-toggle-display-buttonized
  "TAB" #'nnus-summary-button-forward
  "A TAB" #'nnus-summary-button-forward
  "<backtab>" #'nnus-summary-button-backward
  "A <backtab>" #'nnus-summary-button-backward
  "<mouse-2>" #'nnus-mouse-pick-article
  ;; Ancestor, references, thread, and Message-ID referral.
  "^" #'nnus-summary-refer-parent-article
  "A ^" #'nnus-summary-refer-parent-article
  "A r" #'nnus-summary-refer-parent-article
  "A R" #'nnus-summary-refer-references
  "A T" #'nnus-summary-refer-thread
  "A W" #'nnus-warp-to-article
  "M-^" #'nnus-summary-refer-article
  "C-c C-p" #'nnus-summary-make-group-from-search
  ;; Article selection navigation.
  "n" #'nnus-summary-next-unread-article
  "G n" #'nnus-summary-next-unread-article
  "p" #'nnus-summary-prev-unread-article
  "G p" #'nnus-summary-prev-unread-article
  "N" #'nnus-summary-next-article
  "G N" #'nnus-summary-next-article
  "P" #'nnus-summary-prev-article
  "G P" #'nnus-summary-prev-article
  "." #'nnus-summary-first-unread-article
  "G f" #'nnus-summary-first-unread-article
  "," #'nnus-summary-best-unread-article
  "G b" #'nnus-summary-best-unread-article
  "]" #'nnus-summary-next-unseen-article
  "G u" #'nnus-summary-next-unseen-article
  "[" #'nnus-summary-prev-unseen-article
  "G U" #'nnus-summary-prev-unseen-article
  "C-M-n" #'nnus-summary-next-same-subject
  "G C-n" #'nnus-summary-next-same-subject
  "C-M-p" #'nnus-summary-prev-same-subject
  "G C-p" #'nnus-summary-prev-same-subject
  "j" #'nnus-summary-goto-article
  "G j" #'nnus-summary-goto-article
  "l" #'nnus-summary-goto-last-article
  "G l" #'nnus-summary-goto-last-article
  "G o" #'nnus-summary-pop-article
  "k" #'nnus-summary-kill-same-subject-and-select
  "M k" #'nnus-summary-kill-same-subject-and-select
  ;; Display and window controls.
  "C-l" #'nnus-summary-recenter
  "C-t" #'toggle-truncate-lines
  "=" #'nnus-summary-expand-window
  ;; Point-only unread and goto navigation.
  "M-n" #'nnus-summary-next-unread-subject
  "G M-n" #'nnus-summary-next-unread-subject
  "M-p" #'nnus-summary-prev-unread-subject
  "G M-p" #'nnus-summary-prev-unread-subject
  "G g" #'nnus-summary-goto-subject
  ;; Direct marking, clearing, region, and same-subject kill.
  "d" #'nnus-summary-mark-as-read-forward
  "D" #'nnus-summary-mark-as-read-backward
  "!" #'nnus-summary-tick-article-forward
  "u" #'nnus-summary-tick-article-forward
  "U" #'nnus-summary-tick-article-backward
  "?" #'nnus-summary-mark-as-dormant
  "E" #'nnus-summary-mark-as-expirable
  "M-u" #'nnus-summary-clear-mark-forward
  "M-U" #'nnus-summary-clear-mark-backward
  "C-w" #'nnus-summary-mark-region-as-read
  "C-k" #'nnus-summary-kill-same-subject
  "M d" #'nnus-summary-mark-as-read-forward
  "M r" #'nnus-summary-mark-as-read-forward
  "M !" #'nnus-summary-tick-article-forward
  "M t" #'nnus-summary-tick-article-forward
  "M ?" #'nnus-summary-mark-as-dormant
  "M e" #'nnus-summary-mark-as-expirable
  "M x" #'nnus-summary-mark-as-expirable
  "M c" #'nnus-summary-clear-mark-forward
  "M SPC" #'nnus-summary-clear-mark-forward
  "M K" #'nnus-summary-kill-same-subject
  ;; `M M <mark> <move>' precision marking matrix (25 bindings).
  "M M d d" #'nnus-summary-put-mark-as-read
  "M M d n" #'nnus-summary-put-mark-as-read-next
  "M M d N" #'nnus-summary-put-mark-as-read-next-unread
  "M M d p" #'nnus-summary-put-mark-as-read-prev
  "M M d P" #'nnus-summary-put-mark-as-read-prev-unread
  "M M u u" #'nnus-summary-put-mark-as-unread
  "M M u n" #'nnus-summary-put-mark-as-unread-next
  "M M u N" #'nnus-summary-put-mark-as-unread-next-unread
  "M M u p" #'nnus-summary-put-mark-as-unread-prev
  "M M u P" #'nnus-summary-put-mark-as-unread-prev-unread
  "M M ! !" #'nnus-summary-put-mark-as-ticked
  "M M ! n" #'nnus-summary-put-mark-as-ticked-next
  "M M ! N" #'nnus-summary-put-mark-as-ticked-next-unread
  "M M ! p" #'nnus-summary-put-mark-as-ticked-prev
  "M M ! P" #'nnus-summary-put-mark-as-ticked-prev-unread
  "M M ? ?" #'nnus-summary-put-mark-as-dormant
  "M M ? n" #'nnus-summary-put-mark-as-dormant-next
  "M M ? N" #'nnus-summary-put-mark-as-dormant-next-unread
  "M M ? p" #'nnus-summary-put-mark-as-dormant-prev
  "M M ? P" #'nnus-summary-put-mark-as-dormant-prev-unread
  "M M e e" #'nnus-summary-put-mark-as-expirable
  "M M e n" #'nnus-summary-put-mark-as-expirable-next
  "M M e N" #'nnus-summary-put-mark-as-expirable-next-unread
  "M M e p" #'nnus-summary-put-mark-as-expirable-prev
  "M M e P" #'nnus-summary-put-mark-as-expirable-prev-unread
  ;; Process/Prefix workset (`#`, `M P *`, `T #`, `M-&`, `&`).
  "#" #'nnus-summary-mark-as-processable
  "M-#" #'nnus-summary-unmark-as-processable
  "M #" #'nnus-summary-mark-as-processable
  "M M-#" #'nnus-summary-unmark-as-processable
  "M P p" #'nnus-summary-mark-as-processable
  "M P u" #'nnus-summary-unmark-as-processable
  "M P U" #'nnus-summary-unmark-all-processable
  "M P i" #'nnus-summary-invert-processable
  "M P w" #'nnus-summary-save-process-mark
  "M P y" #'nnus-summary-yank-process-mark
  "M P k" #'nnus-summary-kill-process-mark
  "M P b" #'nnus-summary-mark-buffer
  "M P a" #'nnus-summary-mark-all-series
  "M P s" #'nnus-summary-mark-series
  "M P S" #'nnus-summary-mark-sparse-series
  "M P t" #'nnus-summary-mark-thread
  "M P T" #'nnus-summary-unmark-thread
  "M P r" #'nnus-summary-mark-region
  "M P g" #'nnus-summary-unmark-region
  "M P R" #'nnus-summary-mark-by-regexp
  "M P G" #'nnus-summary-unmark-by-regexp
  "M-&" #'nnus-summary-universal-argument
  "&" #'nnus-summary-execute-command
  ;; Thread folding, navigation, kill, toggle, rethread, and sorting.
  "T" nnus-summary-thread-map
  "C-M-h" #'nnus-summary-hide-thread
  "C-M-s" #'nnus-summary-show-thread
  "C-M-t" #'nnus-summary-toggle-threads
  "C-M-k" #'nnus-summary-kill-thread
  "C-M-f" #'nnus-summary-next-thread
  "C-M-b" #'nnus-summary-prev-thread
  "M-<down>" #'nnus-summary-next-thread
  "M-<up>" #'nnus-summary-prev-thread
  "C-c C-s" nnus-summary-sort-map
  ;; Catch-up commands.
  "M C" #'nnus-summary-catchup
  "M C-c" #'nnus-summary-catchup-all
  "M h" #'nnus-summary-catchup-from-here
  "M H" #'nnus-summary-catchup-to-here
  "c" #'nnus-summary-catchup-and-exit
  "Z c" #'nnus-summary-catchup-and-exit
  "Z C" #'nnus-summary-catchup-all-and-exit
  "Z n" #'nnus-summary-catchup-and-goto-next-group
  "Z p" #'nnus-summary-catchup-and-goto-prev-group
  ;; Regenerate, insert marked, reselect, rescan, and save.
  "Y g" #'nnus-summary-prepare
  "Y t" #'nnus-summary-insert-ticked-articles
  "Y d" #'nnus-summary-insert-dormant-articles
  "Y c" #'nnus-summary-insert-cached-articles
  ;; Persistent articles, local expiry, and Agent controls.
  "*" #'nnus-cache-enter-article
  "M-*" #'nnus-cache-remove-article
  "B" nnus-summary-backend-map
  "@" #'nnus-agent-toggle-mark
  "J" nnus-summary-agent-map
  "C-x C-s" #'nnus-summary-reselect-current-group
  "Z R" #'nnus-summary-reselect-current-group
  "M-g" #'nnus-summary-rescan-group
  "Z G" #'nnus-summary-rescan-group
  "Z s" #'nnus-summary-save-newsrc
  ;; Exit and cross-group stepping.
  "q" #'nnus-summary-exit
  "Z Z" #'nnus-summary-exit
  "Z Q" #'nnus-summary-exit
  "Q" #'nnus-summary-exit-no-update
  "Z E" #'nnus-summary-exit-no-update
  "Z N" #'nnus-summary-next-group
  "Z P" #'nnus-summary-prev-group
  ;; Group description and help.
  "C-c C-b" #'nnus-bug
  "C-c TAB" #'nnus-info-find-node
  "C-c C-d" #'nnus-summary-describe-group
  "H i" #'nnus-info-find-node
  "H h" #'nnus-summary-describe-briefly
  "H d" #'nnus-summary-describe-group
  "H v" #'nnus-version)

;;;###autoload
(define-derived-mode nnus-summary-mode textui-mode "nnus-Sum"
  "Major mode for viewing anchored threaded article summaries."
  (buffer-disable-undo)
  (setq-local truncate-lines t)
  (setq-local scroll-margin 0)
  (setq-local scroll-conservatively 101)
  (setq-local cursor-type 'bar)
  (nnus-render-activate-theme-sync)
  (nnus-summary-sync-header-line)
  (setq-local nnus-summary-st (nnus-summary-make-state))
  (setq-local nnus-window-capture-anchor-function
              #'nnus-summary-capture-anchor)
  (setq-local nnus-window-restore-anchor-function
              #'nnus-summary-restore-anchor)
  (add-hook 'window-size-change-functions
            #'nnus-summary-on-resize nil t)
  (add-hook 'nnus-ipc-event-functions #'nnus-summary-handle-event)
  (add-hook 'kill-buffer-hook #'nnus-summary--on-kill nil t))

(defun nnus-summary--on-article-selected (summary-buf aid res)
  "Update SUMMARY-BUF after `article.get' RES returns for AID."
  (when (buffer-live-p summary-buf)
    (with-current-buffer summary-buf
      (nnus-summary--apply-article-selection aid res))))

(defun nnus-summary--on-mime-saved (summary-buf aid res)
  "Reflect `article.part' RES saved-mark update into SUMMARY-BUF for AID."
  (when (buffer-live-p summary-buf)
    (with-current-buffer summary-buf
      (let ((new-mf (plist-get res :mflags)))
        (if (integerp new-mf)
            (nnus-summary-apply-local-mflags
             (vector aid) (lambda (_old) new-mf))
          (nnus-summary-apply-local-mflags
           (vector aid)
           (lambda (old) (logior old nnus-mflag-saved))))))))

(defun nnus-summary--article-context (sum-hint aid-hint)
  "Return Summary context plist for SUM-HINT and AID-HINT."
  (let* ((sum
          (cond
           ((derived-mode-p 'nnus-summary-mode) (current-buffer))
           ((buffer-live-p sum-hint) sum-hint)
           (t (get-buffer nnus-summary-buffer-name))))
         (aid (or aid-hint
                  (and (buffer-live-p sum)
                       (with-current-buffer sum
                         (nnus-summary-aid-at-point)))))
         (view (and (buffer-live-p sum)
                    (buffer-local-value 'nnus-summary-view sum)))
         (gid (and (buffer-live-p sum)
                   (buffer-local-value 'nnus-summary-gid sum)))
         (gname (and (buffer-live-p sum)
                     (buffer-local-value 'nnus-summary-group-name sum)))
         (unread (and (buffer-live-p sum)
                      (buffer-local-value 'nnus-summary-unread sum)))
         (skind (and (buffer-live-p sum)
                     (nnus-summary-s-server-kind (nnus-summary-st sum))))
         (fetched-p
          (and aid (buffer-live-p sum)
               (with-current-buffer sum
                 (let ((row (nnus-summary-row-at-point)))
                   (and row
                        (eql (nnus-summary-row-aid row) aid)
                        (/= (logand (nnus-summary-row-mflags row)
                                    nnus-mflag-fetched)
                            0)))))))
    (list :summary sum
          :aid aid
          :view view
          :group gid
          :group-name gname
          :unread unread
          :server-kind skind
          :fetched-p fetched-p)))

(add-hook 'nnus-article-selected-functions
          #'nnus-summary--on-article-selected)
(add-hook 'nnus-mime-saved-functions
          #'nnus-summary--on-mime-saved)
(setq nnus-article-summary-context-function
      #'nnus-summary--article-context)
(nnus-article-install-delegation nnus-summary-mode-map)

(provide 'nnus-summary)
;;; nnus-summary.el ends here
