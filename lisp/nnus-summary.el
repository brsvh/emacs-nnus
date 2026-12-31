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

;; Top-level entry point, daemon event dispatch, session lifecycle,
;; keymaps, and `nnus-summary-mode' for `*nnus-summary*'.
;;
;; Delegates core state and options to `nnus-summary-core'; TextUI
;; widgets, repainting, and 3-window viewport caching to
;; `nnus-summary-viewport'; marking and Process/Prefix to
;; `nnus-summary-marks'; limiting, threading, sorting, saving, and
;; backend operations to `nnus-summary-ops'; article display and
;; paging to `nnus-summary-article'; and referral and cross-article
;; regexp search to `nnus-summary-refer'.

;;; Code:

(require 'cl-lib)
(require 'nnus-article)
(require 'nnus-group-core)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-render)
(require 'nnus-summary-article)
(require 'nnus-summary-core)
(require 'nnus-summary-marks)
(require 'nnus-summary-ops)
(require 'nnus-summary-refer)
(require 'nnus-summary-viewport)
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

(declare-function nnus-group-next-unread-group "nnus-group"
                  (&optional n))
(declare-function nnus-group-prev-unread-group "nnus-group"
                  (&optional n))
(declare-function nnus-group-select-group "nnus-group"
                  (&optional all))
(declare-function nnus-group-read-group "nnus-group"
                  (&optional all no-article))

;;;; Daemon event handling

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

(defun nnus-summary--event-view-grew (buf payload)
  "Handle `view.grew' PAYLOAD for Summary buffer BUF."
  (when (eql (plist-get payload :view) nnus-summary-view)
    (let ((next-snap (plist-get payload :snap_next))
          (pending (or (plist-get payload :pending) 0)))
      (setq nnus-summary-snap-next next-snap
            nnus-summary-pending-new (+ nnus-summary-pending-new pending))
      (if (and (= nnus-summary-total 0)
               (= nnus-summary-limit-depth 0))
          (progn
            (setq nnus-summary-status nil)
            (nnus-summary--schedule-adopt-snap
             buf nnus-summary-view next-snap))
        (nnus-window-request-refresh buf)))))

(defun nnus-summary--event-job-state (buf payload)
  "Handle `job.state' PAYLOAD for Summary buffer BUF."
  (when (and nnus-summary-sync-job
             (eql (plist-get payload :job) nnus-summary-sync-job))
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
                   (when (and vid (eql nnus-summary-view vid))
                     (nnus-summary-refresh-visible)
                     (nnus-summary-repaint-header)))))))))
       ((equal st "failed")
        (let ((err (or (plist-get payload :error) "sync failed")))
          (setq nnus-summary-sync-job nil
                nnus-summary-status (format "sync error: %s" err))
          (nnus-window-request-refresh buf)
          (message "nnus: %s: %s" nnus-summary-group-name err)))))))

(defun nnus-summary--event-group-counts (buf payload)
  "Handle `group.counts' PAYLOAD for Summary buffer BUF."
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
                     (or (> wb 0) (member sk '("imap" "maildir"))))
            (when (timerp (nnus-summary-s-oplog-refresh-timer st))
              (cancel-timer (nnus-summary-s-oplog-refresh-timer st)))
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
                           (when (and vid (eql nnus-summary-view vid))
                             (nnus-summary-refresh-visible)
                             (nnus-summary-repaint-header))))))))))))))

(defun nnus-summary--event-article-referred (buf payload)
  "Handle `article.referred' PAYLOAD for Summary buffer BUF."
  (when (eql (plist-get payload :view) nnus-summary-view)
    (let ((job (plist-get payload :job))
          (pending nnus-summary-refer-pending)
          (vid nnus-summary-view))
      (if (and pending (eql (plist-get pending :job) job))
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
                              (eql (plist-get nnus-summary-refer-pending
                                              :job)
                                   job))
                     (setq nnus-summary-refer-pending nil)
                     (nnus-summary-apply-refer-outcome
                      mode payload sel-p)))))))
        (when-let* ((snap (plist-get payload :snap)))
          (when (and vid (integerp snap)
                     (not (eql snap nnus-summary-snap)))
            (run-at-time
             0 nil
             (lambda ()
               (when (buffer-live-p buf)
                 (with-current-buffer buf
                   (when (and vid (eql nnus-summary-view vid))
                     (nnus-summary-adopt-snap snap t))))))))))))

(defun nnus-summary-handle-event (topic payload)
  "Handle unsolicited `nnusd' TOPIC PAYLOAD for `*nnus-summary*'."
  (when-let* ((buf (get-buffer nnus-summary-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (pcase topic
          ("view.grew" (nnus-summary--event-view-grew buf payload))
          ("job.state" (nnus-summary--event-job-state buf payload))
          ("group.counts" (nnus-summary--event-group-counts buf payload))
          ("article.referred"
           (nnus-summary--event-article-referred buf payload)))))))

(defun nnus-summary--on-kill ()
  "Release timers, hooks, and daemon view handle when buffer dies."
  (let ((st (nnus-summary-st)))
    (setf (nnus-summary-s-open-seq st)
          (1+ (nnus-summary-s-open-seq st))
          (nnus-summary-s-search-seq st)
          (1+ (nnus-summary-s-search-seq st))
          (nnus-summary-s-view-op-seq st)
          (1+ (nnus-summary-s-view-op-seq st)))
    (when (timerp (nnus-summary-s-resize-timer st))
      (cancel-timer (nnus-summary-s-resize-timer st)))
    (setf (nnus-summary-s-resize-timer st) nil)
    (when (timerp (nnus-summary-s-oplog-refresh-timer st))
      (cancel-timer (nnus-summary-s-oplog-refresh-timer st)))
    (setf (nnus-summary-s-oplog-refresh-timer st) nil))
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

;;;; Rescan, reselect, catch-up exit, and group step

(defun nnus-summary-prepare ()
  "Regenerate the current Summary snapshot without losing position."
  (interactive)
  (let ((st (nnus-summary-st)))
    (cond
     ((and nnus-summary-search-query
           (or (null nnus-summary-gid) (= nnus-summary-gid 0)))
      (nnus-summary-open-search nnus-summary-search-query
                                :scope (nnus-summary-s-search-scope st)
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
            (all (nnus-summary-s-all st))
            (last (nnus-summary-s-last st))
            (eph (nnus-summary-s-ephemeral st))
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
                           :screen-row screen-row))))))

(defun nnus-summary-reselect-current-group (&optional all)
  "Exit and reselect the current newsgroup.
With prefix argument ALL, include read articles or prompt per
`nnus-summary-large-group-threshold'."
  (interactive "P")
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let* ((st (nnus-summary-st))
         (gid nnus-summary-gid)
         (gname nnus-summary-group-name)
         (eph (nnus-summary-s-ephemeral st))
         (ret nnus-summary-return-to)
         (sel (if all
                  (nnus-summary-resolve-selection
                   gname nnus-summary-unread 0
                   nnus-summary-total all eph)
                (list :all (nnus-summary-s-all st)
                      :last (nnus-summary-s-last st)))))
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

(defun nnus-summary--exit-internal (merge-seen)
  "Close Summary view, optionally running MERGE-SEEN, and restore view."
  (let ((st (nnus-summary-st)))
    (setf (nnus-summary-s-open-seq st)
          (1+ (nnus-summary-s-open-seq st))
          (nnus-summary-s-search-seq st)
          (1+ (nnus-summary-s-search-seq st)))
    (let ((ret nnus-summary-return-to)
          (exp-cfg (nnus-summary-s-expanded-config st))
          (buf (current-buffer)))
      (when (fboundp 'nnus-article-close)
        (nnus-article-close))
      (nnus-summary-close-daemon-view merge-seen)
      (when (window-configuration-p exp-cfg)
        (setf (nnus-summary-s-expanded-config st) nil)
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
                         (get-buffer nnus-group-buffer-name))))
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
      (when (and merge-seen (eq ret 'group))
        (when-let* ((gbuf (get-buffer nnus-group-buffer-name)))
          (when (buffer-live-p gbuf)
            (with-current-buffer gbuf
              (ignore-errors (nnus-group-reload)))))))))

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
  (when-let* ((gbuf (get-buffer nnus-group-buffer-name)))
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
  (when-let* ((gbuf (get-buffer nnus-group-buffer-name)))
    (when (buffer-live-p gbuf)
      (pop-to-buffer gbuf)
      (condition-case nil
          (progn
            (nnus-group-prev-unread-group 1)
            (nnus-group-select-group))
        (user-error
         (message "No previous unread group"))))))

(defun nnus-summary-catchup-and-exit (&optional all quietly)
  "Asynchronously mark unread articles read, then exit Summary.
With prefix argument ALL, mark ticked and dormant articles too.
When QUIETLY is non-nil, skip confirmation.  Exits the Summary
buffer non-blockingly once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary-catchup-with-continuation
   all quietly #'nnus-summary-exit))

(defun nnus-summary-catchup-all-and-exit (&optional quietly)
  "Asynchronously mark all articles read, then exit Summary.
When QUIETLY is non-nil, skip confirmation.  Exits non-blockingly
once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary-catchup-and-exit t quietly))

(defun nnus-summary-catchup-and-goto-next-group (&optional all)
  "Asynchronously catch up current group and open next unread group.
With prefix argument ALL, mark ticked and dormant articles too.
Navigates non-blockingly once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary-catchup-with-continuation
   all nil #'nnus-summary-next-group))

(defun nnus-summary-catchup-and-goto-prev-group (&optional all)
  "Asynchronously catch up current group and open previous unread group.
With prefix argument ALL, mark ticked and dormant articles too.
Navigates non-blockingly once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary-catchup-with-continuation
   all nil #'nnus-summary-prev-group))

(defun nnus-summary--reopen-with-extra (ticked dormant label)
  "Reopen current view enabling TICKED and/or DORMANT inclusion.
LABEL is used in the echo-area feedback message."
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let* ((st (nnus-summary-st))
         (prev-total nnus-summary-total)
         (anchor nnus-summary-anchor-aid)
         (screen-row (max 0 (- nnus-summary-anchor-index
                               nnus-summary-start-index)))
         (gid nnus-summary-gid)
         (all (nnus-summary-s-all st))
         (last (nnus-summary-s-last st))
         (eph (nnus-summary-s-ephemeral st))
         (mode nnus-summary-layout-mode)
         (sort nnus-summary-sort)
         (ret nnus-summary-return-to)
         (inc-t (or ticked (nnus-summary-s-include-ticked st)))
         (inc-d (or dormant (nnus-summary-s-include-dormant st))))
    (nnus-summary-open
     :group gid
     :all all
     :last last
     :ephemeral eph
     :include-ticked inc-t
     :include-dormant inc-d
     :mode mode
     :sort sort
     :return-to ret
     :auto-sync nil
     :anchor-aid anchor
     :screen-row screen-row
     :on-ready
     (lambda (buf)
       (with-current-buffer buf
         (let ((added (max 0 (- nnus-summary-total prev-total))))
           (if (> added 0)
               (message "Inserted %d %s article%s"
                        added label (if (= added 1) "" "s"))
             (message "No additional %s articles for this group"
                      label))))))))

(defun nnus-summary-insert-ticked-articles ()
  "Insert all ticked articles for this group into `*nnus-summary*'."
  (interactive)
  (nnus-summary--reopen-with-extra t nil "ticked"))

(defun nnus-summary-insert-dormant-articles ()
  "Insert all dormant articles for this group into `*nnus-summary*'."
  (interactive)
  (nnus-summary--reopen-with-extra nil t "dormant"))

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

(nnus-article-install-delegation nnus-summary-mode-map)

(provide 'nnus-summary)
;;; nnus-summary.el ends here
