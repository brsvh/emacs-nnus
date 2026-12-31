;;; nnus-browse.el --- Paginated remote group browse buffer for nnus -*- lexical-binding: t; -*-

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

;; Major mode (`nnus-browse-mode') and two-phase paginated TextUI
;; block-widget view for `*nnus-browse*'.  Supports paginated active
;; group browsing over large upstream NNTP and IMAP servers, wildcard
;; filtering, batch subscription toggling, group description lookup,
;; writable folder deletion, and foreign server browsing (`B').
;;
;; Required by `nnus-server' without any reverse dependency back to
;; `nnus-server'.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-group-core)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(autoload 'nnus-summary-open "nnus-summary"
  "Open `*nnus-summary*' for a newsgroup." nil)
(autoload 'nnus-summary-resolve-selection "nnus-summary"
  "Resolve article selection counts for entering a newsgroup." nil)

;;;; Customization Options and Buffer-Local State

(defvar nnus-browse-buffer-name "*nnus-browse*"
  "Name of the nnus server browse buffer.")

(defcustom nnus-browse-page-size 500
  "Number of groups fetched per page in `*nnus-browse*'."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 1))
  :group 'nnus-server)

(defcustom nnus-browse-foreign-retention 'on-exit
  "Retention policy for unsubscribed foreign servers browsed via `B'.
`on-exit' deletes unsubscribed temporary servers when closing
`*nnus-browse*'.  `session' keeps them until daemon restart.
`persistent' stores them permanently like regular servers.
Subscribing to any group automatically promotes a temporary
server to persistent."
  :type '(choice
          (const :tag "Delete unsubscribed foreign server on exit"
                 on-exit)
          (const :tag "Keep for current daemon session" session)
          (const :tag "Persist across restarts" persistent))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(on-exit session persistent)))
  :group 'nnus-server)

(defvar-local nnus-browse--sid nil
  "Numeric server ID currently browsed in `*nnus-browse*'.")

(defvar-local nnus-browse--server-name nil
  "Server name currently browsed in `*nnus-browse*'.")

(defvar-local nnus-browse--rows nil
  "List of positional browse row vectors on the current page.")

(defvar-local nnus-browse--pattern nil
  "Active wildcard or substring filter pattern in `*nnus-browse*'.")

(defvar-local nnus-browse--offset 0
  "Zero-based page offset currently displayed in `*nnus-browse*'.")

(defvar-local nnus-browse--total 0
  "Total matching groups across all pages in `*nnus-browse*'.")

(defvar-local nnus-browse--return-to 'server
  "Buffer role (`server' or `group') restored when exiting browse.")

(defvar-local nnus-browse--dirty-groups nil
  "Non-nil when subscriptions changed during this browse session.")

(defvar-local nnus-browse--active-fetched nil
  "Unix timestamp of the server's last `LIST ACTIVE' fetch, or nil.")

(defvar-local nnus-browse--ephemeral nil
  "Non-nil when browsing an unpromoted temporary foreign server.")

(defvar-local nnus-browse--status nil
  "Optional transient status text displayed in `*nnus-browse*'.")

(defvar-local nnus-browse--active-job nil
  "Job ID of an in-flight active-list refresh for `*nnus-browse*'.")

(defvar-local nnus-browse--reload-seq 0
  "Monotonic sequence discarding stale async browse page reloads.")

(defvar-local nnus-browse--pending-spans nil
  "Span descriptors produced by browse layout for `:textui-attach'.")

;;;; Positional Row Accessors

(defsubst nnus-browse--row-name (row)
  "Return the newsgroup name string from positional browse ROW."
  (aref row 0))

(defsubst nnus-browse--row-status (row)
  "Return the INN active status string from positional browse ROW."
  (aref row 1))

(defsubst nnus-browse--row-count (row)
  "Return the estimated article count from positional browse ROW."
  (aref row 4))

(defsubst nnus-browse--row-level (row)
  "Return the subscription level (1..9) from positional browse ROW."
  (aref row 5))

(defsubst nnus-browse--row-desc (row)
  "Return the cached description string from positional browse ROW."
  (aref row 6))

;;;; `*nnus-browse*' Two-Phase Paginated Block Widget

(defun nnus-browse--rows-layout (_widget width)
  "Lay out one browse page as plain text and spans for WIDTH."
  (let* ((rows nnus-browse--rows)
         (w (max 12 (or width 80)))
         (avail (max 8 (1- w)))
         (parts nil)
         (spans nil)
         (offset 0)
         (idx 0))
    (if (null rows)
        (progn
          (setq nnus-browse--pending-spans nil)
          (concat "  "
                  (nnus-render-fit-width
                   "(No matching groups on this server)"
                   (max 4 (- avail 2)))
                  "\n"))
      (let* ((compact-p (< avail 28))
             (desc-on (>= avail 62))
             (name-col (if compact-p 4 15))
             (desc-col (if desc-on
                           (min (+ name-col 38)
                                (max (+ name-col 18)
                                     (/ (* avail 60) 100)))
                         avail))
             (name-max (max 1 (- desc-col name-col (if desc-on 1 0))))
             (desc-max (if desc-on (max 0 (- avail desc-col)) 0))
             (col-span (- desc-col name-col)))
        (dolist (row rows)
          (let* ((name (nnus-browse--row-name row))
                 (status (or (nnus-browse--row-status row) "-"))
                 (st-ch (if (> (length status) 0)
                            (substring status 0 1)
                          "-"))
                 (cnt (or (nnus-browse--row-count row) 0))
                 (lvl (or (nnus-browse--row-level row) 8))
                 (sub-p (<= lvl 5))
                 (flag (cond
                        (sub-p "S")
                        ((= lvl 8) "Z")
                        ((>= lvl 9) "K")
                        (t "U")))
                 (desc (nnus-browse--row-desc row))
                 (prefix (if compact-p
                             (format "%s %s " flag st-ch)
                           (format "%s [%s] %8d " flag st-ch cnt)))
                 (pref-w (string-width prefix))
                 (eff-nmax (max 1 (min name-max (- avail pref-w))))
                 (fit-name (nnus-window-fit-width name eff-nmax))
                 (used-left (+ pref-w (nnus-window-str-width fit-name)))
                 (gap-n (if desc-on
                            (max 1 (- col-span
                                      (nnus-window-str-width fit-name)))
                          0))
                 (eff-dmax (if desc-on
                               (min desc-max
                                    (max 0 (- avail used-left gap-n)))
                             0))
                 (has-desc (and desc-on (> eff-dmax 3)
                                (stringp desc)
                                (not (string-empty-p desc))))
                 (fit-desc (and has-desc
                                (nnus-window-fit-width desc eff-dmax)))
                 (gap (if has-desc (make-string gap-n ?\s) ""))
                 (line (if has-desc
                           (concat prefix fit-name gap fit-desc "\n")
                         (concat prefix fit-name "\n")))
                 (name-beg (+ offset (length prefix)))
                 (name-end (+ name-beg (length fit-name)))
                 (desc-beg (+ name-end (length gap)))
                 (line-end (+ offset (length line)))
                 (nm-face (if sub-p
                              'nnus-browse-subscribed
                            'nnus-browse-unsubscribed)))
            (push line parts)
            (push (vector offset name-beg name-end desc-beg line-end
                          idx nm-face has-desc)
                  spans)
            (setq offset line-end
                  idx (1+ idx))))
        (setq nnus-browse--pending-spans (nreverse spans))
        (apply #'concat (nreverse parts))))))

(defun nnus-browse--rows-attach (widget from to)
  "Apply read-only markers and faces to browse block WIDGET FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (sp nnus-browse--pending-spans)
      (let ((beg (+ from (aref sp 0)))
            (nm-beg (+ from (aref sp 1)))
            (nm-end (+ from (aref sp 2)))
            (ds-beg (+ from (aref sp 3)))
            (end (+ from (aref sp 4)))
            (idx (aref sp 5))
            (nm-face (aref sp 6))
            (has-desc (aref sp 7)))
        (put-text-property beg (1+ beg) 'nnus-browse-idx idx)
        (put-text-property beg nm-beg 'face 'nnus-browse-status)
        (put-text-property nm-beg nm-end 'face nm-face)
        (when has-desc
          (put-text-property ds-beg end
                             'face 'nnus-group-description))))
    (setq nnus-browse--pending-spans nil)))

(define-widget 'nnus-browse-rows 'default
  "Top-level block widget rendering `*nnus-browse*' rows."
  :textui-layout #'nnus-browse--rows-layout
  :textui-attach #'nnus-browse--rows-attach)

(defun nnus-browse--header-text ()
  "Build header text for `*nnus-browse*'."
  (let* ((shown (length nnus-browse--rows))
         (start (if (> shown 0) (1+ nnus-browse--offset) 0))
         (end (+ nnus-browse--offset shown))
         (pat (if (and nnus-browse--pattern
                       (not (string-empty-p nnus-browse--pattern)))
                  (format "  filter=%s" nnus-browse--pattern)
                ""))
         (st (if (and nnus-browse--status
                      (not (string-empty-p nnus-browse--status)))
                 (format "  [%s]" nnus-browse--status)
               "")))
    (format
     "Browse %s  [%d-%d / %d]%s%s  (u sub, d desc, / filter, g refresh, q back)"
     (or nnus-browse--server-name "?")
     start end nnus-browse--total pat st)))

(defun nnus-browse--render-header-line ()
  "Return the sticky four-zone `header-line-format' string for Browse."
  (let* ((shown (length nnus-browse--rows))
         (start (if (> shown 0) (1+ nnus-browse--offset) 0))
         (end (+ nnus-browse--offset shown))
         (action (propertize "[Browse]" 'face 'nnus-header-line-action))
         (info (or nnus-browse--server-name "?"))
         (extras nil))
    (when (and nnus-browse--pattern
               (not (string-empty-p nnus-browse--pattern)))
      (push (format "filter=%s" nnus-browse--pattern) extras))
    (when nnus-browse--ephemeral
      (push "ephemeral" extras))
    (when (and nnus-browse--status
               (not (string-empty-p nnus-browse--status)))
      (push (propertize nnus-browse--status 'face 'nnus-ui-info)
            extras))
    (nnus-render-header-line
     action info
     (when extras (mapconcat #'identity (nreverse extras) " · "))
     (format "%d-%d / %d" start end nnus-browse--total)
     (window-body-width))))

(defun nnus-browse--sync-header-line ()
  "Sync `*nnus-browse*' `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-browse--render-header-line)))))

(defun nnus-browse--render (_state)
  "Render `*nnus-browse*' into TextUI widgets."
  (nnus-browse--sync-header-line)
  (if nnus-ui-use-header-line
      (list (list :type 'nnus-browse-rows))
    (list
     (list :type :text
           :value (propertize (nnus-browse--header-text)
                              'face 'nnus-header)
           :wrap 'greedy
           :align 'left)
     (list :type 'nnus-window-newline)
     (list :type 'nnus-browse-rows))))

;;;; `*nnus-browse*' Pagination, Navigation, and Actions

(defun nnus-browse--idx-at-point (&optional pos)
  "Return the zero-based page row index at POS (or point), or nil."
  (save-excursion
    (when pos (goto-char pos))
    (get-text-property (line-beginning-position) 'nnus-browse-idx)))

(defun nnus-browse--goto-idx (idx)
  "Move point to browse row index IDX on the current page."
  (let ((pos (text-property-any (point-min) (point-max)
                                'nnus-browse-idx idx)))
    (when pos
      (goto-char pos)
      t)))

(defun nnus-browse--capture-anchor ()
  "Capture semantic `(GROUP-NAME . IDX)' anchor at point in browse."
  (when-let* ((idx (nnus-browse--idx-at-point))
              (row (nth idx nnus-browse--rows)))
    (cons (nnus-browse--row-name row) idx)))

(defun nnus-browse--restore-anchor (anchor)
  "Restore point in `*nnus-browse*' from semantic ANCHOR."
  (when (and (consp anchor) nnus-browse--rows)
    (let* ((name (car anchor))
           (fallback (cdr anchor))
           (pos (cl-position name nnus-browse--rows
                             :key #'nnus-browse--row-name
                             :test #'equal)))
      (nnus-browse--goto-idx
       (or pos (min fallback (1- (length nnus-browse--rows))))))))

(defun nnus-browse--apply-page
    (res &optional goto-last preserve-anchor)
  "Install `server.browse' response RES into `*nnus-browse*'.
When GOTO-LAST is non-nil, move point to the final row.  When
PRESERVE-ANCHOR is non-nil, keep the current semantic group anchor."
  (let* ((anchor (and preserve-anchor (nnus-browse--capture-anchor)))
         (raw (plist-get res :rows))
         (rows (if (vectorp raw) (append raw nil) nil))
         (job (plist-get res :job))
         (skipped (plist-get res :refresh_skipped)))
    (setq nnus-browse--sid (plist-get res :server_id)
          nnus-browse--server-name (plist-get res :server)
          nnus-browse--rows rows
          nnus-browse--offset (or (plist-get res :offset) 0)
          nnus-browse--total (or (plist-get res :total) 0)
          nnus-browse--active-fetched (plist-get res :active_fetched)
          nnus-browse--ephemeral (eq (plist-get res :ephemeral) t))
    (cond
     (job
      (setq nnus-browse--active-job job
            nnus-browse--status "refreshing active list..."))
     ((equal skipped "cold_auth")
      (setq nnus-browse--status
            "cached (cold auth; press g to refresh)"))
     ((not preserve-anchor)
      (setq nnus-browse--status nil)))
    (when (derived-mode-p 'textui-mode)
      (if preserve-anchor
          (nnus-window-refresh-preserving-anchor (current-buffer))
        (textui-refresh (current-buffer)))
      (cond
       ((and preserve-anchor anchor
             (nnus-browse--restore-anchor anchor))
        t)
       (rows
        (nnus-browse--goto-idx
         (if goto-last (1- (length rows)) 0)))))))

(defun nnus-browse--reload-current-page-async (buf)
  "Reload current page of browse buffer BUF without revalidation."
  (when (and (buffer-live-p buf) (nnus-ipc-connected-p))
    (with-current-buffer buf
      (when nnus-browse--sid
        (setq nnus-browse--reload-seq (1+ nnus-browse--reload-seq))
        (let* ((seq nnus-browse--reload-seq)
               (params (list :server_id nnus-browse--sid
                             :offset (max 0 nnus-browse--offset)
                             :limit nnus-browse-page-size
                             :refresh :false
                             :no_revalidate t))
               (params (if (and nnus-browse--pattern
                                (not (string-empty-p
                                      nnus-browse--pattern)))
                           (append params
                                   (list :pattern
                                         nnus-browse--pattern))
                         params)))
          (nnus-ipc-call-async
           "server.browse"
           params
           (lambda (res _blob)
             (when (and (buffer-live-p buf)
                        (eql seq (buffer-local-value
                                  'nnus-browse--reload-seq buf)))
               (with-current-buffer buf
                 (setq nnus-browse--status nil
                       nnus-browse--active-job nil)
                 (nnus-browse--apply-page res nil t))))
           (lambda (err)
             (when (and (buffer-live-p buf)
                        (eql seq (buffer-local-value
                                  'nnus-browse--reload-seq buf)))
               (with-current-buffer buf
                 (setq nnus-browse--status
                       (format "reload failed: %s"
                               (or (plist-get err :msg) "error")))
                 (nnus-window-request-refresh buf 0.01))))))))))

(defun nnus-browse--handle-event (topic payload)
  "Handle daemon push event TOPIC with PAYLOAD for `*nnus-browse*'."
  (when-let* ((buf (get-buffer nnus-browse-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (pcase topic
          ("job.state"
           (let ((sid (plist-get payload :server_id))
                 (kind (plist-get payload :kind))
                 (st (plist-get payload :state))
                 (err (plist-get payload :error)))
             (when (and (eql sid nnus-browse--sid)
                        (member kind
                                '("server-active" "group-describe")))
               (cond
                ((member st '("queued" "running"))
                 (setq nnus-browse--status
                       (if (equal kind "group-describe")
                           "fetching descriptions..."
                         "refreshing active list..."))
                 (nnus-window-request-refresh buf 0.02))
                ((equal st "done")
                 (setq nnus-browse--status nil
                       nnus-browse--active-job nil)
                 (run-at-time 0 nil
                              #'nnus-browse--reload-current-page-async
                              buf))
                ((equal st "failed")
                 (setq nnus-browse--active-job nil
                       nnus-browse--status
                       (format "failed: %s" (or err "error")))
                 (nnus-window-request-refresh buf 0.02))))))
          ("sync.progress"
           (when (and (equal (plist-get payload :server)
                             nnus-browse--server-name)
                      (equal (plist-get payload :phase) "active"))
             (let ((done (or (plist-get payload :done) 0)))
               (setq nnus-browse--status
                     (if (> done 0)
                         (format "active list: %d groups" done)
                       "refreshing active list..."))
               (nnus-window-request-refresh buf)))))))))

(defun nnus-browse--on-kill ()
  "Detach browse event hook when `*nnus-browse*' is killed."
  (let ((others
         (seq-filter
          (lambda (b)
            (and (not (eq b (current-buffer)))
                 (with-current-buffer b
                   (derived-mode-p 'nnus-browse-mode))))
          (buffer-list))))
    (unless others
      (remove-hook 'nnus-ipc-event-functions
                   #'nnus-browse--handle-event))))

(defun nnus-browse--load-page
    (offset &optional refresh goto-last no-revalidate)
  "Load page at OFFSET in `*nnus-browse*' (REFRESH when non-nil).
When GOTO-LAST is non-nil, place point on the last row of the page.
When NO-REVALIDATE is non-nil, skip background TTL revalidation."
  (setq nnus-browse--reload-seq (1+ nnus-browse--reload-seq))
  (let* ((params (list :server_id nnus-browse--sid
                       :offset (max 0 offset)
                       :limit nnus-browse-page-size
                       :refresh (if refresh t :false)
                       :no_revalidate (if no-revalidate t :false)))
         (params (if (and nnus-browse--pattern
                          (not (string-empty-p nnus-browse--pattern)))
                     (append params
                             (list :pattern nnus-browse--pattern))
                   params))
         (res (car (nnus-ipc-call "server.browse" params))))
    (nnus-browse--apply-page res goto-last nil)
    res))

(defun nnus-browse-next-page ()
  "Advance to the next page in `*nnus-browse*'."
  (interactive)
  (let ((next-off (+ nnus-browse--offset nnus-browse-page-size)))
    (if (< next-off nnus-browse--total)
        (nnus-browse--load-page next-off nil nil t)
      (message "Already on last page"))))

(defun nnus-browse-prev-page ()
  "Move to the previous page in `*nnus-browse*'."
  (interactive)
  (if (> nnus-browse--offset 0)
      (nnus-browse--load-page
       (max 0 (- nnus-browse--offset nnus-browse-page-size))
       nil t t)
    (message "Already on first page")))

(defun nnus-browse-next-group (&optional arg)
  "Move point down ARG groups in `*nnus-browse*', stepping pages."
  (interactive "p")
  (let* ((n (or arg 1))
         (step (if (< n 0) -1 1))
         (rem (abs n)))
    (while (> rem 0)
      (let* ((cur (nnus-browse--idx-at-point))
             (len (length nnus-browse--rows)))
        (cond
         ((zerop len)
          (setq rem 0))
         ((null cur)
          (nnus-browse--goto-idx (if (> step 0) 0 (1- len)))
          (setq rem (1- rem)))
         ((and (> step 0) (< (1+ cur) len))
          (nnus-browse--goto-idx (1+ cur))
          (setq rem (1- rem)))
         ((and (< step 0) (> cur 0))
          (nnus-browse--goto-idx (1- cur))
          (setq rem (1- rem)))
         ((and (> step 0)
               (< (+ nnus-browse--offset len) nnus-browse--total))
          (nnus-browse--load-page (+ nnus-browse--offset len) nil nil t)
          (setq rem (1- rem)))
         ((and (< step 0) (> nnus-browse--offset 0))
          (nnus-browse--load-page
           (max 0 (- nnus-browse--offset nnus-browse-page-size))
           nil t t)
          (setq rem (1- rem)))
         (t
          (setq rem 0)))))))

(defun nnus-browse-prev-group (&optional arg)
  "Move point up ARG groups in `*nnus-browse*', stepping pages."
  (interactive "p")
  (nnus-browse-next-group (- (or arg 1))))

(defun nnus-browse-filter (pattern)
  "Filter `*nnus-browse*' groups by substring or wildcard PATTERN."
  (interactive
   (list (read-string "Filter groups (empty clears): "
                      nnus-browse--pattern)))
  (setq nnus-browse--pattern
        (unless (string-empty-p (string-trim pattern))
          (string-trim pattern)))
  (nnus-browse--load-page 0 nil nil t))

(defun nnus-browse-refresh ()
  "Refresh the server active list and reload the current browse page.
Dispatches a non-blocking background `LIST ACTIVE' job (honoring
`nnus-ipc-remote-wait-policy') and repaints in place on completion."
  (interactive)
  (let* ((res (nnus-browse--load-page nnus-browse--offset t nil nil))
         (job (plist-get res :job)))
    (if (and job (nnus-ipc-should-wait-p t nil))
        (let ((wait (nnus-ipc-wait-jobs
                     (list job) nil
                     (format "Refreshing %s"
                             nnus-browse--server-name))))
          (when (eq (plist-get wait :status) 'done)
            (setq nnus-browse--status nil)
            (nnus-browse--load-page nnus-browse--offset nil nil t)
            (message "Refreshed %d groups on %s"
                     nnus-browse--total nnus-browse--server-name)))
      (if job
          (message "Refreshing active list on %s (job #%d)..."
                   nnus-browse--server-name job)
        (message "Refreshed %d groups on %s"
                 nnus-browse--total nnus-browse--server-name)))))

(defun nnus-browse-toggle-subscription-at-point (&optional arg)
  "Toggle subscription for ARG groups starting at point in browse."
  (interactive "p")
  (let* ((n (max 1 (abs (or arg 1))))
         (start-idx (or (nnus-browse--idx-at-point)
                        (user-error "No group on current line")))
         (end-idx (min (length nnus-browse--rows) (+ start-idx n)))
         (to-sub nil)
         (to-unsub nil)
         (targets nil))
    (cl-loop for i from start-idx below end-idx
             for row = (nth i nnus-browse--rows)
             do (push (cons i row) targets)
             (if (<= (or (nnus-browse--row-level row) 8) 5)
                 (push (nnus-browse--row-name row) to-unsub)
               (push (nnus-browse--row-name row) to-sub)))
    (when to-sub
      (nnus-ipc-call "group.subscribe"
                     (list :server nnus-browse--server-name
                           :names (vconcat (nreverse to-sub))
                           :level 3))
      (setq nnus-browse--ephemeral nil))
    (when to-unsub
      (let* ((gres (car (nnus-ipc-call
                         "group.list"
                         (list :min_level 1
                               :max_level 9
                               :server nnus-browse--server-name))))
             (grows (plist-get gres :rows))
             (want (make-hash-table :test 'equal))
             (gids nil))
        (dolist (nm to-unsub)
          (puthash nm t want))
        (when (vectorp grows)
          (dotimes (i (length grows))
            (let ((gr (aref grows i)))
              (when (gethash (aref gr 5) want)
                (push (aref gr 0) gids)))))
        (when gids
          (nnus-ipc-call "group.level"
                         (list :targets (vconcat gids)
                               :level 6)))))
    (dolist (pair targets)
      (let ((row (cdr pair)))
        (aset row 5 (if (<= (or (nnus-browse--row-level row) 8) 5)
                        6
                      3))))
    (setq nnus-browse--dirty-groups t)
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (nnus-browse--goto-idx
     (min (1- (length nnus-browse--rows)) end-idx))
    (message "Toggled subscription on %d group%s"
             (length targets)
             (if (= (length targets) 1) "" "s"))))

(defun nnus-browse-describe-group (&optional refresh)
  "Display the description of the group at point in `*nnus-browse*'.
With prefix argument REFRESH, dispatch a non-blocking background
`LIST NEWSGROUPS' job and update asynchronously on completion."
  (interactive "P")
  (let* ((idx (or (nnus-browse--idx-at-point)
                  (user-error "No group on current line")))
         (row (nth idx nnus-browse--rows))
         (name (nnus-browse--row-name row))
         (desc (nnus-browse--row-desc row))
         (has-jobs nil)
         (skipped nil))
    (when (or refresh (null desc))
      (let* ((gres (car (nnus-ipc-call
                         "group.list"
                         (list :min_level 1
                               :max_level 9
                               :server nnus-browse--server-name
                               :pattern name))))
             (grows (plist-get gres :rows))
             (gid nil))
        (when (vectorp grows)
          (dotimes (i (length grows))
            (let ((gr (aref grows i)))
              (when (equal (aref gr 5) name)
                (setq gid (aref gr 0))))))
        (when gid
          (let* ((dres (car (nnus-ipc-call
                             "group.describe"
                             (list :groups (vector gid)
                                   :refresh (if refresh t :false)))))
                 (drows (plist-get dres :rows))
                 (jobs (plist-get dres :jobs)))
            (setq has-jobs (and (vectorp jobs) (> (length jobs) 0))
                  skipped (plist-get dres :refresh_skipped))
            (when (and (vectorp drows) (> (length drows) 0))
              (setq desc (aref (aref drows 0) 1)))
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
            (when (stringp desc)
              (aset row 6 desc)
              (when (derived-mode-p 'textui-mode)
                (nnus-window-refresh-preserving-anchor
                 (current-buffer))))))))
    (cond
     (has-jobs
      (message "%s: %s (refreshing in background...)"
               name (or desc "(fetching...)")))
     ((equal skipped "cold_auth")
      (message "%s: %s (cached; C-u to refresh)"
               name (or desc "(no description)")))
     (t
      (message "%s: %s" name (or desc "(no description)"))))))

(defun nnus-browse--open-group-at-point (&optional all)
  "Open `*nnus-summary*' for the browsed group at point with ALL."
  (let* ((idx (nnus-browse--idx-at-point))
         (row (and idx (nth idx nnus-browse--rows))))
    (unless row
      (user-error "No group on current line"))
    (let* ((name (nnus-browse--row-name row))
           (cnt (or (nnus-browse--row-count row) 0))
           (lvl (or (nnus-browse--row-level row) 8))
           (eph (> lvl 5))
           (sel (nnus-summary-resolve-selection
                 name cnt 0 cnt (or all '(4)) eph)))
      (when sel
        (nnus-summary-open :server-id nnus-browse--sid
                           :group-name name
                           :all (plist-get sel :all)
                           :last (plist-get sel :last)
                           :ephemeral eph
                           :return-to 'browse)))))

(defun nnus-browse-select-group (&optional all)
  "Select the browsed newsgroup at point in `*nnus-summary*'.
Optional prefix argument ALL controls article selection."
  (interactive "P")
  (nnus-browse--open-group-at-point all))

(defun nnus-browse-read-group (&optional all)
  "Enter the browsed newsgroup at point in `*nnus-summary*'.
Optional prefix argument ALL controls article selection."
  (interactive "P")
  (nnus-browse--open-group-at-point all))

(defun nnus-browse-delete-group (&optional force)
  "Delete the browsed writable group at point (`<delete>').
With prefix argument FORCE, also delete non-empty folders and all
their articles.  Prompts for double confirmation interactively and
dispatches `group.delete' asynchronously without blocking Emacs."
  (interactive "P")
  (let* ((idx (or (nnus-browse--idx-at-point)
                  (user-error "No group on current line")))
         (row (nth idx nnus-browse--rows))
         (name (nnus-browse--row-name row))
         (force-p (and force t))
         (buf (current-buffer))
         (gres (car (nnus-ipc-call
                     "group.list"
                     (list :min_level 1
                           :max_level 9
                           :server nnus-browse--server-name
                           :pattern name))))
         (grows (plist-get gres :rows))
         (gid nil))
    (when (vectorp grows)
      (dotimes (i (length grows))
        (let ((gr (aref grows i)))
          (when (equal (aref gr 5) name)
            (setq gid (aref gr 0))))))
    (unless gid
      (user-error "Group `%s' is not registered locally" name))
    (when (or (not (called-interactively-p 'interactive))
              (and (yes-or-no-p
                    (format
                     "Delete group `%s'%s? "
                     name
                     (if force-p " and ALL its articles" "")))
                   (yes-or-no-p
                    (format "Really permanently delete `%s'? " name))))
      (setq nnus-browse--status (format "deleting %s..." name))
      (nnus-window-request-refresh buf 0.01)
      (nnus-ipc-call-async
       "group.delete"
       (list :group_id gid :force (if force-p t :false))
       (lambda (_res _blob)
         (when (buffer-live-p buf)
           (with-current-buffer buf
             (setq nnus-browse--dirty-groups t
                   nnus-browse--status nil)
             (nnus-browse--load-page
              nnus-browse--offset nnus-browse--pattern nil)))
         (message "Deleted group `%s'" name))
       (lambda (err)
         (let ((msg (or (and (listp err) (plist-get err :msg))
                        (format "%s" err))))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (setq nnus-browse--status
                     (format "delete failed: %s" msg))
               (nnus-window-request-refresh buf 0.01)))
           (message "Delete group failed: %s" msg)))))))

(defun nnus-browse-describe-briefly ()
  "Display a one-line summary of `*nnus-browse*' keys."
  (interactive)
  (message
   "RET:read u:sub/unsub d:desc <delete>:del /:filter g:refresh q:exit"))

(defun nnus-browse-exit ()
  "Exit `*nnus-browse*' and return to `*nnus-server*' or `*nnus-group*'."
  (interactive)
  (let ((bbuf (current-buffer))
        (dirty nnus-browse--dirty-groups)
        (ret nnus-browse--return-to)
        (eph nnus-browse--ephemeral)
        (sid nnus-browse--sid))
    (when (and (eq nnus-browse-foreign-retention 'on-exit)
               eph sid (nnus-ipc-connected-p))
      (ignore-errors
        (nnus-ipc-call "server.remove"
                       (list :server_id sid :if_ephemeral t))))
    (when (and dirty (get-buffer nnus-group-buffer-name))
      (with-current-buffer (get-buffer nnus-group-buffer-name)
        (ignore-errors (nnus-group-restart))))
    (let ((target (or (and (eq ret 'server)
                           (get-buffer "*nnus-server*"))
                      (get-buffer nnus-group-buffer-name))))
      (when (buffer-live-p target)
        (let ((win (nnus-window-display-in-role target nil)))
          (select-window win))))
    (when (buffer-live-p bbuf)
      (kill-buffer bbuf))))

;;;; Keymap, Major Mode, and Entry Points

(defvar-keymap nnus-browse-mode-map
  :doc "Keymap for `nnus-browse-mode'."
  "<remap> <self-insert-command>" #'undefined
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
  "n" #'nnus-browse-next-group
  "N" #'nnus-browse-next-group
  "M-n" #'nnus-browse-next-group
  "p" #'nnus-browse-prev-group
  "P" #'nnus-browse-prev-group
  "M-p" #'nnus-browse-prev-group
  "DEL" #'nnus-browse-prev-group
  "<delete>" #'nnus-browse-delete-group
  "u" #'nnus-browse-toggle-subscription-at-point
  "RET" #'nnus-browse-select-group
  "=" #'nnus-browse-select-group
  "SPC" #'nnus-browse-read-group
  "d" #'nnus-browse-describe-group
  "?" #'nnus-browse-describe-briefly
  "/" #'nnus-browse-filter
  "g" #'nnus-browse-refresh
  "]" #'nnus-browse-next-page
  ">" #'nnus-browse-next-page
  "[" #'nnus-browse-prev-page
  "<" #'nnus-browse-prev-page
  "q" #'nnus-browse-exit
  "Q" #'nnus-browse-exit
  "l" #'nnus-browse-exit
  "L" #'nnus-browse-exit
  "C-c C-c" #'nnus-browse-exit
  "C-c C-b" #'nnus-bug
  "C-c TAB" #'nnus-info-find-node)

;;;###autoload
(define-derived-mode nnus-browse-mode textui-mode "nnus-Browse"
  "Major mode for browsing available newsgroups on a server."
  (setq-local truncate-lines t)
  (setq-local cursor-type 'bar)
  (nnus-render-activate-theme-sync)
  (nnus-browse--sync-header-line)
  (setq-local nnus-window-capture-anchor-function
              #'nnus-browse--capture-anchor)
  (setq-local nnus-window-restore-anchor-function
              #'nnus-browse--restore-anchor)
  (add-hook 'nnus-ipc-event-functions #'nnus-browse--handle-event)
  (add-hook 'kill-buffer-hook #'nnus-browse--on-kill nil t))

;;;###autoload
(defun nnus-browse-open (sid &optional pattern refresh return-to)
  "Open `*nnus-browse*' for server SID.
Optional PATTERN filters group names, REFRESH fetches a fresh
active list, and RETURN-TO chooses `server' or `group' on exit."
  (nnus-ipc-ensure-connection)
  (let* ((params (list :server_id sid
                       :offset 0
                       :limit nnus-browse-page-size
                       :refresh (if refresh t :false)))
         (params (if (and pattern (not (string-empty-p pattern)))
                     (append params (list :pattern pattern))
                   params))
         (res (car (nnus-ipc-call "server.browse" params)))
         (buf (nnus-window-open-role
               'browse nnus-browse-buffer-name
               #'nnus-browse-mode #'nnus-browse--render nil)))
    (with-current-buffer buf
      (setq nnus-browse--reload-seq (1+ nnus-browse--reload-seq)
            nnus-browse--pattern pattern
            nnus-browse--return-to (or return-to 'server)
            nnus-browse--dirty-groups nil)
      (nnus-browse--apply-page res nil nil)
      (let ((job (plist-get res :job)))
        (when (and job
                   (nnus-ipc-should-wait-p
                    (and refresh t) (null nnus-browse--rows)))
          (let ((wait (nnus-ipc-wait-jobs
                       (list job) nil
                       (format "Browsing %s"
                               nnus-browse--server-name))))
            (when (eq (plist-get wait :status) 'done)
              (setq nnus-browse--status nil)
              (nnus-browse--load-page 0 nil nil t))))))
    buf))

;;;###autoload
(defun nnus-group-browse-foreign-server (host port tls)
  "Browse a foreign read-only NNTP server at HOST, PORT, and TLS.
Opens `*nnus-browse*' immediately with any cached rows and starts a
non-blocking background `LIST ACTIVE' job (honoring
`nnus-ipc-remote-wait-policy')."
  (interactive
   (let* ((h (read-string "Foreign NNTP host: "))
          (tl (completing-read
               "TLS mode: " '("implicit" "starttls" "none")
               nil t nil nil
               (if (member h '("127.0.0.1" "localhost" "::1"))
                   "none" "implicit")))
          (def-port (if (equal tl "implicit") "563" "119"))
          (p (string-to-number
              (read-string (format "Port (%s): " def-port)
                           nil nil def-port))))
     (list h p tl)))
  (nnus-ipc-ensure-connection)
  (let* ((eph (if (eq nnus-browse-foreign-retention 'persistent)
                  :false
                t))
         (params (list :foreign_host host
                       :foreign_port port
                       :foreign_tls tls
                       :ephemeral eph
                       :offset 0
                       :limit nnus-browse-page-size
                       :refresh t))
         (do-wait (and (fboundp 'nnus-ipc-should-wait-p)
                       (nnus-ipc-should-wait-p t t)))
         (buf (nnus-window-open-role
               'browse nnus-browse-buffer-name
               #'nnus-browse-mode #'nnus-browse--render nil)))
    (if do-wait
        (let ((res (car (nnus-ipc-call "server.browse" params))))
          (with-current-buffer buf
            (setq nnus-browse--reload-seq
                  (1+ nnus-browse--reload-seq)
                  nnus-browse--pattern nil
                  nnus-browse--return-to 'group
                  nnus-browse--dirty-groups nil)
            (nnus-browse--apply-page res nil nil)
            (let ((job (plist-get res :job)))
              (when (and job
                         (nnus-ipc-should-wait-p
                          t (null nnus-browse--rows)))
                (let ((wait (nnus-ipc-wait-jobs
                             (list job) nil
                             (format "Browsing %s" host))))
                  (when (eq (plist-get wait :status) 'done)
                    (setq nnus-browse--status nil)
                    (nnus-browse--load-page 0 nil nil t)))))))
      (let ((seq nil)
            (retention nnus-browse-foreign-retention))
        (with-current-buffer buf
          (setq nnus-browse--reload-seq (1+ nnus-browse--reload-seq)
                seq nnus-browse--reload-seq
                nnus-browse--sid nil
                nnus-browse--server-name host
                nnus-browse--rows nil
                nnus-browse--offset 0
                nnus-browse--total 0
                nnus-browse--pattern nil
                nnus-browse--return-to 'group
                nnus-browse--dirty-groups nil
                nnus-browse--ephemeral (not (eq eph :false))
                nnus-browse--active-job nil
                nnus-browse--status
                (format "connecting to %s..." host))
          (when (derived-mode-p 'textui-mode)
            (textui-refresh buf)))
        (nnus-ipc-call-async
         "server.browse" params
         (lambda (res _blob)
           (if (and (buffer-live-p buf)
                    (eql seq (buffer-local-value
                              'nnus-browse--reload-seq buf)))
               (with-current-buffer buf
                 (nnus-browse--apply-page res nil nil))
             (when (and (eq retention 'on-exit)
                        (eq (plist-get res :ephemeral) t)
                        (integerp (plist-get res :server_id))
                        (nnus-ipc-connected-p))
               (nnus-ipc-call-async
                "server.remove"
                (list :server_id (plist-get res :server_id)
                      :if_ephemeral t)
                #'ignore #'ignore))))
         (lambda (err)
           (when (and (buffer-live-p buf)
                      (eql seq (buffer-local-value
                                'nnus-browse--reload-seq buf)))
             (with-current-buffer buf
               (setq nnus-browse--status
                     (format "browse failed: %s"
                             (or (plist-get err :msg) "error")))
               (nnus-window-request-refresh buf 0.01)))))))
    buf))

(provide 'nnus-browse)
;;; nnus-browse.el ends here
