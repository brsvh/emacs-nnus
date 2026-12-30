;;; nnus-server.el --- Server and browse buffers for nnus -*- lexical-binding: t; -*-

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

;; Major modes and TextUI block-widget views for `*nnus-server*' and
;; `*nnus-browse*'.  Supports server open/close/deny lifecycle,
;; paginated active-list browsing for large remote servers, batch
;; subscription toggling, group description lookup, bogus-group
;; checks, and declarative non-secret `config.toml' editing.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(autoload 'nnus-agent-apply-policy-result "nnus-agent"
  "Sync cached plugged state and covered servers from policy reply."
  nil)
(autoload 'nnus-agent-add-server "nnus-agent"
  "Enroll the server at point in declarative Agent coverage." t)
(autoload 'nnus-agent-remove-server "nnus-agent"
  "Remove the server at point from declarative Agent coverage." t)
(autoload 'nnus-agent-toggle-plugged "nnus-agent"
  "Toggle whether nnus is plugged or unplugged." t)
(autoload 'nnus-server-read-ephemeral-search-group "nnus-search"
  "Search all groups on the server at point." t)
(autoload 'nnus-summary-open "nnus-summary"
  "Open `*nnus-summary*' for a newsgroup." nil)
(autoload 'nnus-summary-resolve-selection "nnus-summary"
  "Resolve article selection counts for entering a newsgroup." nil)

(defvar nnus-server-buffer-name "*nnus-server*"
  "Name of the nnus server list buffer.")

(defvar nnus-browse-buffer-name "*nnus-browse*"
  "Name of the nnus server browse buffer.")

(defvar nnus-server-info-buffer-name "*nnus-server-info*"
  "Name of the read-only buffer showing one server definition.")

(defcustom nnus-browse-page-size 500
  "Number of groups fetched per page in `*nnus-browse*'."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 1))
  :group 'nnus-server)

(defcustom nnus-server-bogus-cache-seconds 300
  "Maximum cache age in seconds reused by `nnus-group-check-bogus-groups'.
When all subscribed NNTP servers have an active list fresher than
this window and no prefix argument is given, bogus groups are
checked immediately against SQLite without re-fetching."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 0))
  :group 'nnus-server)

(defcustom nnus-server-bogus-confirm-policy 'focused
  "Confirmation policy when `nnus-group-check-bogus-groups' finds hits.
`focused' prompts only if `*nnus-group*' is the active buffer and
no minibuffer is open (otherwise reports and lets the user re-run
instantly from cache).  `always' prompts when safe.  `report'
only prints findings without killing.  `auto-kill' kills
immediately without prompting."
  :type '(choice
          (const :tag "Prompt only when focused in *nnus-group*"
                 focused)
          (const :tag "Always prompt when minibuffer is inactive"
                 always)
          (const :tag "Report only without killing" report)
          (const :tag "Auto-kill without prompting" auto-kill))
  :set (lambda (sym val)
         (nnus-util-set-choice
          sym val '(focused always report auto-kill)))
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

(defvar nnus-server--kill-ring nil
  "Stack of `(NAME . TOML-SNIPPET)' pairs killed from `*nnus-server*'.")

(defvar-local nnus-server--rows nil
  "List of positional server row vectors in `*nnus-server*'.")

(defvar-local nnus-server--index nil
  "Hash table mapping `sid' to its mutable row vector.")

(defvar-local nnus-server--status nil
  "Optional transient status text displayed in `*nnus-server*'.")

(defvar-local nnus-server--pending-spans nil
  "Span descriptors produced by server layout for `:textui-attach'.")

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

(defvar-local nnus-server--config-reload-p nil
  "Non-nil in a `config.toml' buffer opened by `nnus-server-edit-server'.")

;;;; Positional row accessors

(defsubst nnus-server--row-sid (row)
  "Return the integer server ID from positional server ROW."
  (aref row 0))

(defsubst nnus-server--row-kind (row)
  "Return the protocol kind string from positional server ROW."
  (aref row 1))

(defsubst nnus-server--row-name (row)
  "Return the server name string from positional server ROW."
  (aref row 2))

(defsubst nnus-server--row-state (row)
  "Return the runtime state string from positional server ROW."
  (aref row 3))

(defsubst nnus-server--row-groups (row)
  "Return the total known group count from positional server ROW."
  (aref row 4))

(defsubst nnus-server--row-caps (row)
  "Return the parsed capability plist from positional server ROW."
  (aref row 5))

(defsubst nnus-server--row-active-fetched (row)
  "Return the last `LIST ACTIVE' Unix timestamp from server ROW."
  (and (> (length row) 6) (aref row 6)))

(defsubst nnus-server--row-ephemeral-p (row)
  "Return non-nil when positional server ROW is ephemeral."
  (and (> (length row) 7) (eq (aref row 7) t)))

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

;;;; Shared formatting helpers

(defun nnus-server--state-face (state)
  "Return the semantic face corresponding to server STATE."
  (pcase state
    ("opened" 'nnus-server-opened)
    ("opening" 'nnus-header-status)
    ("denied" 'nnus-server-denied)
    ("error" 'nnus-server-error)
    (_ 'nnus-server-closed)))

(defun nnus-server--caps-summary (caps)
  "Return a concise capability summary string for CAPS plist."
  (if (not (listp caps))
      ""
    (let ((parts nil)
          (tls (plist-get caps :tls_version))
          (comp (plist-get caps :compression_active))
          (auth (plist-get caps :authenticated))
          (impl (plist-get caps :implementation)))
      (when (and (stringp tls) (not (string-empty-p tls)))
        (push tls parts))
      (when (eq comp t)
        (push "deflate" parts))
      (when (eq auth t)
        (push "auth" parts))
      (when (and (stringp impl) (not (string-empty-p impl)))
        (push impl parts))
      (string-join (nreverse parts) " "))))

;;;; `*nnus-server*' two-phase block widget

(defun nnus-server--state-glyph-key (state)
  "Return glyph key symbol for server STATE."
  (pcase state
    ("opened" 'server-open)
    ("opening" 'server-opening)
    ("offline" 'server-offline)
    ("denied" 'server-denied)
    ("error" 'server-error)
    (_ 'server-closed)))

(defun nnus-server--rows-layout (_widget width)
  "Lay out server rows as plain text and span descriptors for WIDTH."
  (let* ((rows nnus-server--rows)
         (w (max 40 width))
         (gtbl (nnus-render-glyph-table))
         (parts nil)
         (spans nil)
         (offset 0))
    (if (null rows)
        (progn
          (setq nnus-server--pending-spans nil)
          "  (No servers configured; press `a' to add one)\n")
      (let* ((name-col 26)
             (meta-col (min 52 (max 38 (/ (* w 55) 100))))
             (name-max (max 8 (- meta-col name-col 1)))
             (caps-max (max 8 (- w meta-col 1))))
        (dolist (row rows)
          (let* ((sid (nnus-server--row-sid row))
                 (kind (nnus-server--row-kind row))
                 (name (nnus-server--row-name row))
                 (state (nnus-server--row-state row))
                 (groups (nnus-server--row-groups row))
                 (caps (nnus-server--caps-summary
                        (nnus-server--row-caps row)))
                 (gkey (nnus-server--state-glyph-key state))
                 (glyph (nnus-render-glyph gkey gtbl))
                 (st-face (nnus-server--state-face state))
                 (g-face (nnus-render-glyph-face st-face gkey))
                 (lead (format " %s " glyph))
                 (kind-s (format "{%s}" kind))
                 (prefix (format "%s%-7s (%-6s) " lead kind-s state))
                 (pad1 (make-string
                        (max 1 (- name-col (string-width prefix)))
                        ?\s))
                 (fit-name (nnus-window-fit-width name name-max))
                 (meta-str (if (string-empty-p caps)
                               (format "%d groups" groups)
                             (format "%d groups  %s" groups caps)))
                 (fit-meta (nnus-window-fit-width meta-str caps-max))
                 (pad2 (make-string
                        (max 1 (- meta-col
                                  (+ (string-width prefix)
                                     (length pad1)
                                     (nnus-window-str-width
                                      fit-name))))
                        ?\s))
                 (line (concat prefix pad1 fit-name pad2 fit-meta "\n"))
                 (g-beg (1+ offset))
                 (g-end (+ g-beg (length glyph)))
                 (state-beg (+ offset (length lead) 8))
                 (state-end (+ state-beg (length state) 2))
                 (name-beg (+ offset (length prefix) (length pad1)))
                 (name-end (+ name-beg (length fit-name)))
                 (meta-beg (+ name-end (length pad2)))
                 (line-end (+ offset (length line))))
            (push line parts)
            (push (vector offset state-beg state-end
                          name-beg name-end meta-beg line-end
                          sid st-face g-beg g-end g-face)
                  spans)
            (setq offset line-end)))
        (setq nnus-server--pending-spans (nreverse spans))
        (apply #'concat (nreverse parts))))))

(defun nnus-server--rows-attach (widget from to)
  "Apply read-only markers and faces to server block WIDGET FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (sp nnus-server--pending-spans)
      (let ((beg (+ from (aref sp 0)))
            (st-beg (+ from (aref sp 1)))
            (st-end (+ from (aref sp 2)))
            (nm-beg (+ from (aref sp 3)))
            (nm-end (+ from (aref sp 4)))
            (mt-beg (+ from (aref sp 5)))
            (end (+ from (aref sp 6)))
            (sid (aref sp 7))
            (st-face (aref sp 8))
            (g-beg (+ from (aref sp 9)))
            (g-end (+ from (aref sp 10)))
            (g-face (aref sp 11)))
        (put-text-property beg (1+ beg) 'nnus-sid sid)
        (put-text-property beg st-beg 'face 'nnus-server-meta)
        (when (< g-beg g-end)
          (put-text-property g-beg g-end 'face g-face))
        (put-text-property st-beg st-end 'face st-face)
        (put-text-property nm-beg nm-end 'face 'nnus-server-name)
        (put-text-property nm-beg nm-end 'mouse-face 'highlight)
        (put-text-property nm-beg nm-end 'follow-link t)
        (put-text-property mt-beg end 'face 'nnus-server-meta)))
    (setq nnus-server--pending-spans nil)))

(define-widget 'nnus-server-rows 'default
  "Top-level block widget rendering `*nnus-server*' rows."
  :textui-layout #'nnus-server--rows-layout
  :textui-attach #'nnus-server--rows-attach)

(defun nnus-server--header-text ()
  "Build header text for `*nnus-server*'."
  (let* ((plug (if nnus-plugged "" " [UNPLUGGED]"))
         (base (format "Servers [%d]%s"
                       (length nnus-server--rows) plug)))
    (if (and nnus-server--status
             (not (string-empty-p nnus-server--status)))
        (format "%s  --  %s" base nnus-server--status)
      (format "%s  (RET browse, O open, C close, L offline, D deny, q back)"
              base))))

(defun nnus-server--render-header-line ()
  "Return the sticky four-zone `header-line-format' string for Servers."
  (let* ((total (length nnus-server--rows))
         (opened (cl-count-if
                  (lambda (r) (equal (nnus-server--row-state r) "opened"))
                  nnus-server--rows))
         (action (if nnus-plugged
                     (propertize "[Servers]"
                                 'face 'nnus-header-line-action)
                   (propertize "[Offline]" 'face 'nnus-ui-warning)))
         (extra (when (and nnus-server--status
                           (not (string-empty-p nnus-server--status)))
                  (propertize nnus-server--status 'face 'nnus-ui-info)))
         (stats (format "%d open · %d servers" opened total)))
    (nnus-render-header-line
     action "Configured Servers" extra stats (window-body-width))))

(defun nnus-server--sync-header-line ()
  "Sync `*nnus-server*' `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-server--render-header-line)))))

(defun nnus-server--render (_state)
  "Render `*nnus-server*' into TextUI widgets."
  (nnus-server--sync-header-line)
  (if nnus-ui-use-header-line
      (list (list :type 'nnus-server-rows))
    (list
     (list :type :text
           :value (propertize (nnus-server--header-text)
                              'face 'nnus-header)
           :wrap 'greedy
           :align 'left)
     (list :type 'nnus-window-newline)
     (list :type 'nnus-server-rows))))

;;;; `*nnus-server*' state, navigation, and actions

(defun nnus-server--sid-at-point (&optional pos)
  "Return the server ID at POS (or point), or nil."
  (save-excursion
    (when pos (goto-char pos))
    (get-text-property (line-beginning-position) 'nnus-sid)))

(defun nnus-server--require-sid ()
  "Return the server ID at point or signal `user-error'."
  (or (nnus-server--sid-at-point)
      (user-error "No server on current line")))

(defun nnus-server--goto-sid (sid)
  "Move point to the row for server SID, returning non-nil if found."
  (let ((pos (text-property-any (point-min) (point-max)
                                'nnus-sid sid)))
    (when pos
      (goto-char pos)
      t)))

(defun nnus-server--goto-first ()
  "Move point to the first server row if any."
  (let ((pos (next-single-property-change
              (point-min) 'nnus-sid)))
    (cond
     ((get-text-property (point-min) 'nnus-sid)
      (goto-char (point-min))
      t)
     (pos
      (goto-char pos)
      t)
     (t nil))))

(defun nnus-server--capture-anchor ()
  "Capture the semantic server ID anchor at point."
  (nnus-server--sid-at-point))

(defun nnus-server--restore-anchor (sid)
  "Restore point in `*nnus-server*' to server SID."
  (and sid (nnus-server--goto-sid sid)))

(defun nnus-server--set-rows (rows)
  "Install server ROWS into `*nnus-server*' and refresh display."
  (let ((cur-sid (nnus-server--sid-at-point))
        (tbl (make-hash-table :test 'eql)))
    (dolist (row rows)
      (puthash (nnus-server--row-sid row) row tbl))
    (setq nnus-server--rows rows
          nnus-server--index tbl)
    (when (derived-mode-p 'textui-mode)
      (nnus-window-refresh-preserving-anchor (current-buffer))
      (unless (and cur-sid (nnus-server--goto-sid cur-sid))
        (nnus-server--goto-first)))))

(defun nnus-server--query-rows ()
  "Fetch server rows from `nnusd' via `server.list'."
  (let* ((res (car (nnus-ipc-call "server.list" nil)))
         (raw (plist-get res :rows)))
    (if (vectorp raw)
        (append raw nil)
      nil)))

(defun nnus-server-next-server (&optional arg)
  "Move point down ARG server rows in `*nnus-server*'."
  (interactive "p")
  (let* ((n (or arg 1))
         (step (if (< n 0) -1 1))
         (count (abs n))
         (moved nil))
    (dotimes (_ count)
      (let ((start (point))
            (found nil))
        (while (and (not found) (= (forward-line step) 0))
          (when (nnus-server--sid-at-point)
            (setq found t moved t)))
        (unless found
          (goto-char start))))
    (unless moved
      (message "No more servers"))))

(defun nnus-server-prev-server (&optional arg)
  "Move point up ARG server rows in `*nnus-server*'."
  (interactive "p")
  (nnus-server-next-server (- (or arg 1))))

(defun nnus-server-list-servers ()
  "Refresh the server list in `*nnus-server*'."
  (interactive)
  (setq nnus-server--status nil)
  (nnus-server--set-rows (nnus-server--query-rows))
  (message "Listed %d server%s"
           (length nnus-server--rows)
           (if (= (length nnus-server--rows) 1) "" "s")))

(defun nnus-server--apply-state-pairs (pairs)
  "Update in-memory server row states from `[SID STATE]' PAIRS."
  (when (and (vectorp pairs) nnus-server--index)
    (dotimes (i (length pairs))
      (let* ((pair (aref pairs i))
             (sid (aref pair 0))
             (st (aref pair 1))
             (row (gethash sid nnus-server--index)))
        (when (and row (stringp st))
          (aset row 3 st))))))

(defun nnus-server-open-server ()
  "Open the server at point and probe its capabilities.
Clears offline or denied state and starts a non-blocking background
probe job, updating `*nnus-server*' when `server.state' arrives."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (row (and nnus-server--index (gethash sid nnus-server--index)))
         (name (if row (nnus-server--row-name row) (format "%d" sid)))
         (res (car (nnus-ipc-call
                    "server.open" (list :server_id sid))))
         (st (plist-get res :state))
         (jobs (plist-get res :jobs)))
    (nnus-server--apply-state-pairs (plist-get res :rows))
    (if (and (vectorp jobs) (> (length jobs) 0))
        (progn
          (setq nnus-server--status (format "opening %s..." name))
          (nnus-window-refresh-preserving-anchor (current-buffer))
          (if (nnus-ipc-should-wait-p t nil)
              (let ((wait (nnus-ipc-wait-jobs
                           jobs nil (format "Opening %s" name))))
                (setq nnus-server--status nil)
                (nnus-server--set-rows (nnus-server--query-rows))
                (pcase (plist-get wait :status)
                  ('done (message "Opened server %s" name))
                  ('failed (message "Open %s failed: %s"
                                    name (plist-get wait :error)))
                  (_ nil)))
            (message "Opening server %s in background..." name)))
      (nnus-server-list-servers)
      (message "Server %s state: %s" name st))))

(defun nnus-server-open-all-servers ()
  "Open all non-local permanent servers.
Starts non-blocking background probe jobs per server and refreshes
`*nnus-server*' in place as `server.state' events arrive."
  (interactive)
  (let* ((res (car (nnus-ipc-call "server.open" (list :all t))))
         (rows (plist-get res :rows))
         (jobs (plist-get res :jobs))
         (count (if (vectorp rows) (length rows) 0)))
    (nnus-server--apply-state-pairs rows)
    (if (and (vectorp jobs) (> (length jobs) 0))
        (progn
          (setq nnus-server--status
                (format "opening %d server%s..."
                        count (if (= count 1) "" "s")))
          (nnus-window-refresh-preserving-anchor (current-buffer))
          (if (nnus-ipc-should-wait-p t nil)
              (let ((wait (nnus-ipc-wait-jobs
                           jobs nil "Opening servers")))
                (setq nnus-server--status nil)
                (nnus-server--set-rows (nnus-server--query-rows))
                (when (eq (plist-get wait :status) 'done)
                  (message "Opened %d server%s"
                           count (if (= count 1) "" "s"))))
            (message "Opening %d server%s in background..."
                     count (if (= count 1) "" "s"))))
      (nnus-server-list-servers)
      (message "Opened %d server%s"
               count (if (= count 1) "" "s")))))

(defun nnus-server-close-server ()
  "Close the server at point and evict its pooled connections."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.close" (list :server_id sid))))
         (st (plist-get res :state)))
    (nnus-server-list-servers)
    (message "Server %d state: %s" sid st)))

(defun nnus-server-close-all-servers ()
  "Close all non-local servers."
  (interactive)
  (let* ((res (car (nnus-ipc-call "server.close" (list :all t))))
         (rows (plist-get res :rows)))
    (nnus-server-list-servers)
    (message "Closed %d server%s"
             (if (vectorp rows) (length rows) 0)
             (if (and (vectorp rows) (= (length rows) 1)) "" "s"))))

(defun nnus-server-deny-server ()
  "Mark the server at point denied so nnus will not open it."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.close"
                    (list :server_id sid :deny t))))
         (st (plist-get res :state)))
    (nnus-server-list-servers)
    (message "Server %d state: %s" sid st)))

(defun nnus-server-remove-denials ()
  "Clear denied status from all denied servers."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "server.close"
                    (list :remove_denials t))))
         (rows (plist-get res :rows))
         (n (if (vectorp rows) (length rows) 0)))
    (nnus-server-list-servers)
    (message "Cleared denial on %d server%s"
             n (if (= n 1) "" "s"))))

(defun nnus-server-show-server ()
  "Display the redacted configuration and capabilities of server."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.status" (list :server_id sid))))
         (buf (get-buffer-create nnus-server-info-buffer-name)))
    (with-current-buffer buf
      (let ((inhibit-read-only t))
        (erase-buffer)
        (insert (format "Server:      %s (sid=%d, kind=%s)\n"
                        (plist-get res :name)
                        (plist-get res :server_id)
                        (plist-get res :kind)))
        (insert (format "State:       %s (active conns=%d)\n"
                        (plist-get res :state)
                        (or (plist-get res :conns) 0)))
        (insert (format "Groups:      %d total (%d subscribed)\n"
                        (or (plist-get res :groups) 0)
                        (or (plist-get res :subscribed) 0)))
        (when-let* ((cfg-file (plist-get res :config_file)))
          (insert (format "Config file: %s\n" cfg-file)))
        (when-let* ((err (plist-get res :last_error)))
          (insert (format "Last error:  %s\n" err)))
        (insert "\nRedacted configuration:\n")
        (insert (pp-to-string (plist-get res :config)))
        (when-let* ((caps (plist-get res :caps)))
          (insert "\nCapabilities:\n")
          (insert (pp-to-string caps)))
        (goto-char (point-min)))
      (special-mode))
    (display-buffer buf)))

(defun nnus-server-scan-server ()
  "Scan subscribed groups on the server at point via `sync.now'.
Dispatches a non-blocking background overview sync job in `nnusd'."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (row (and nnus-server--index (gethash sid nnus-server--index)))
         (srv-name (and row (nnus-server--row-name row)))
         (gres (car (nnus-ipc-call
                     "group.list"
                     (list :min_level 1
                           :max_level 5
                           :server srv-name))))
         (grows (plist-get gres :rows))
         (gids nil))
    (when (vectorp grows)
      (dotimes (i (length grows))
        (push (aref (aref grows i) 0) gids)))
    (if (null gids)
        (message "No subscribed groups on server %s"
                 (or srv-name sid))
      (let* ((sres (car (nnus-ipc-call
                         "sync.now"
                         (list :groups (vconcat (nreverse gids))))))
             (job (plist-get sres :job)))
        (setq nnus-server--status (format "sync job #%d" job))
        (nnus-window-request-refresh (current-buffer) 0.01)
        (message "Started sync job #%d for %d group%s"
                 job (length gids)
                 (if (= (length gids) 1) "" "s"))))))

(defun nnus-server-regenerate-server ()
  "Refresh the active group list of the server at point.
Submits a non-blocking background `LIST ACTIVE' job and updates
server counts asynchronously upon completion."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.browse"
                    (list :server_id sid :limit 1 :refresh t))))
         (srv (plist-get res :server))
         (job (plist-get res :job)))
    (if job
        (progn
          (setq nnus-server--status
                (format "refreshing %s..." srv))
          (nnus-window-request-refresh (current-buffer) 0.01)
          (if (nnus-ipc-should-wait-p t nil)
              (let ((wait (nnus-ipc-wait-jobs
                           (list job) nil
                           (format "Refreshing %s" srv))))
                (setq nnus-server--status nil)
                (nnus-server--set-rows (nnus-server--query-rows))
                (pcase (plist-get wait :status)
                  ('done
                   (message "Refreshed active groups on %s" srv))
                  ('failed
                   (message "Refresh %s failed: %s"
                            srv (plist-get wait :error)))
                  (_ nil)))
            (message "Refreshing active groups on %s (job #%d)..."
                     srv job)))
      (nnus-server-list-servers)
      (message "Refreshed active groups on %s" srv))))

(defun nnus-server-compact-server ()
  "Run store maintenance for the server at point."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.compact"
                    (list :server_id sid))))
         (pages (or (plist-get res :pages_checkpointed) 0)))
    (message "Compacted store for server %d (%d WAL frames)"
             sid pages)))

;;;###autoload
(defun nnus-server-current-info ()
  "Return `(SID . NAME)' for the server at point, or signal `user-error'."
  (let* ((sid (nnus-server--require-sid))
         (row (and nnus-server--index
                   (gethash sid nnus-server--index)))
         (name (if row
                   (nnus-server--row-name row)
                 (format "server#%d" sid))))
    (cons sid name)))

(defun nnus-server-offline-server ()
  "Set the server at point offline so nnus skips network I/O."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (row (and nnus-server--index
                   (gethash sid nnus-server--index)))
         (name (if row (nnus-server--row-name row) (format "%d" sid)))
         (res (car (nnus-ipc-call
                    "agent.policy"
                    (list :op "set-server-offline"
                          :server_id sid
                          :offline t)))))
    (nnus-agent-apply-policy-result res)
    (when row (aset row 3 "offline"))
    (nnus-window-refresh-preserving-anchor (current-buffer))
    (message "Set server %s offline" name)))

(defun nnus-server-add-server
    (name host port tls compress auth-provider)
  "Add a non-secret server definition NAME in `config.toml'.
HOST, PORT, TLS, COMPRESS, and AUTH-PROVIDER define the server
without passing any passwords over IPC."
  (interactive
   (let* ((nm (read-string "Server name: "))
          (h (read-string "Host: "))
          (tl (completing-read
               "TLS mode: " '("implicit" "starttls" "none")
               nil t nil nil
               (if (member h '("127.0.0.1" "localhost" "::1"))
                   "none" "implicit")))
          (def-port (cond
                     ((equal tl "implicit") "563")
                     ((member h '("127.0.0.1" "localhost")) "1119")
                     (t "119")))
          (p-str (read-string (format "Port (%s): " def-port)
                              nil nil def-port))
          (p (string-to-number p-str))
          (comp (completing-read
                 "Compression: " '("auto" "off" "on")
                 nil t nil nil
                 (if (equal tl "none") "off" "auto")))
          (ap (completing-read
               "Credential provider: " '("none" "pass" "authinfo")
               nil t nil nil "none")))
     (list nm h p tl comp ap)))
  (let* ((params (list :name name
                       :kind "nntp"
                       :host host
                       :port port
                       :tls tls
                       :compress compress
                       :read_only t))
         (params (if (and auth-provider
                          (not (equal auth-provider "none")))
                     (append params
                             (list :auth_provider auth-provider))
                   params))
         (res (car (nnus-ipc-call "server.upsert" params))))
    (nnus-server-list-servers)
    (nnus-server--goto-sid (plist-get res :server_id))
    (message "Saved server %s to %s"
             (plist-get res :name)
             (plist-get res :config_file))))

(defun nnus-server--after-config-save ()
  "Reload `nnusd' configuration after saving `config.toml'."
  (when (and nnus-server--config-reload-p (nnus-ipc-connected-p))
    (condition-case err
        (let ((res (car (nnus-ipc-call "server.reload" nil))))
          (when-let* ((sbuf (get-buffer nnus-server-buffer-name)))
            (when (buffer-live-p sbuf)
              (with-current-buffer sbuf
                (nnus-server--set-rows (nnus-server--query-rows)))))
          (message "Reloaded %d server%s from %s"
                   (or (plist-get res :servers) 0)
                   (if (= (or (plist-get res :servers) 0) 1) "" "s")
                   (plist-get res :config_file)))
      (error
       (message "nnus: server.reload failed: %s"
                (error-message-string err))))))

(defun nnus-server-edit-server ()
  "Open `config.toml' positioned at the server definition at point.
Saving the file automatically invokes `server.reload' in `nnusd'."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (st (car (nnus-ipc-call
                   "server.status" (list :server_id sid))))
         (name (plist-get st :name))
         (cfg-file (plist-get st :config_file)))
    (unless (and (stringp cfg-file) (not (string-empty-p cfg-file)))
      (user-error "Daemon did not report a config.toml path"))
    (let ((buf (find-file-other-window cfg-file)))
      (with-current-buffer buf
        (setq-local nnus-server--config-reload-p t)
        (add-hook 'after-save-hook
                  #'nnus-server--after-config-save nil t)
        (goto-char (point-min))
        (when (re-search-forward
               (format "^\\[servers\\.%s\\]" (regexp-quote name))
               nil t)
          (beginning-of-line)))
      (message "Edit [servers.%s] and save (C-x C-s) to reload nnusd"
               name))))

(defun nnus-server-copy-server (new-name)
  "Copy the server definition at point to NEW-NAME in `config.toml'."
  (interactive "sCopy server to new name: ")
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.copy"
                    (list :server_id sid :to new-name)))))
    (nnus-server-list-servers)
    (nnus-server--goto-sid (plist-get res :server_id))
    (message "Copied server to %s" (plist-get res :name))))

(defun nnus-server-kill-server ()
  "Remove the server at point from `config.toml' and push to kill ring."
  (interactive)
  (let* ((sid (nnus-server--require-sid))
         (res (car (nnus-ipc-call
                    "server.remove" (list :server_id sid))))
         (name (plist-get res :name))
         (toml (plist-get res :removed_toml)))
    (when (and (stringp toml) (not (string-empty-p toml)))
      (push (cons name toml) nnus-server--kill-ring))
    (nnus-server-list-servers)
    (message "Killed server %s%s"
             name
             (if (eq (plist-get res :deleted_row) t)
                 ""
               " (preserved existing groups in disabled state)"))))

(defun nnus-server-yank-server ()
  "Restore the most recently killed server into `config.toml'."
  (interactive)
  (unless nnus-server--kill-ring
    (user-error "Server kill ring is empty"))
  (let* ((entry (car nnus-server--kill-ring))
         (name (car entry))
         (toml (cdr entry))
         (res (car (nnus-ipc-call
                    "server.yank"
                    (list :name name :toml toml)))))
    (pop nnus-server--kill-ring)
    (nnus-server-list-servers)
    (nnus-server--goto-sid (plist-get res :server_id))
    (message "Yanked server %s" (plist-get res :name))))

(defun nnus-server-read-server ()
  "Browse newsgroups on the server at point in `*nnus-browse*'."
  (interactive)
  (let ((sid (nnus-server--require-sid)))
    (nnus-browse-open sid nil nil 'server)))

(defun nnus-server-read-server-in-server-buffer ()
  "Browse newsgroups on the server at point."
  (interactive)
  (nnus-server-read-server))

(defun nnus-server-pick-server (event)
  "Select and browse the server clicked by mouse EVENT."
  (interactive "e")
  (mouse-set-point event)
  (nnus-server-read-server))

(defun nnus-server-exit ()
  "Exit `*nnus-server*' and return to `*nnus-group*'."
  (interactive)
  (let ((sbuf (current-buffer))
        (gbuf (get-buffer nnus-group-buffer-name)))
    (when (buffer-live-p gbuf)
      (let ((win (nnus-window-display-in-role gbuf nil)))
        (select-window win)))
    (when (buffer-live-p sbuf)
      (kill-buffer sbuf))))

(defun nnus-server--handle-event (topic payload)
  "Handle daemon push event TOPIC with PAYLOAD for `*nnus-server*'."
  (when-let* ((buf (get-buffer nnus-server-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (pcase topic
          ("server.state"
           (let* ((sid (plist-get payload :server_id))
                  (st (plist-get payload :state))
                  (groups (plist-get payload :groups))
                  (caps (plist-get payload :caps))
                  (fetched (plist-get payload :active_fetched))
                  (err (plist-get payload :error))
                  (row (and nnus-server--index
                            (gethash sid nnus-server--index))))
             (when row
               (when (stringp st)
                 (aset row 3 st))
               (when (integerp groups)
                 (aset row 4 groups))
               (when caps
                 (aset row 5 caps))
               (when (and (integerp fetched) (> (length row) 6))
                 (aset row 6 fetched))
               (when (and (equal st "error") (stringp err))
                 (setq nnus-server--status
                       (format "%s error: %s"
                               (nnus-server--row-name row) err)))
               (nnus-window-request-refresh buf 0.02))))
          ("sync.progress"
           (let ((srv (or (plist-get payload :server) ""))
                 (phase (or (plist-get payload :phase) "sync"))
                 (done (or (plist-get payload :done) 0))
                 (total (or (plist-get payload :total) 0)))
             (setq nnus-server--status
                   (if (> total 0)
                       (format "%s %s (%d/%d)" phase srv done total)
                     (format "%s %s..." phase srv)))
             (nnus-window-request-refresh buf)))
          ("job.state"
           (let ((st (plist-get payload :state))
                 (err (plist-get payload :error)))
             (cond
              ((equal st "done")
               (setq nnus-server--status nil)
               (nnus-window-request-refresh buf))
              ((equal st "failed")
               (setq nnus-server--status
                     (format "failed: %s" (or err "error")))
               (nnus-window-request-refresh buf))))))))))

(defun nnus-server--on-kill ()
  "Remove server event hook when `*nnus-server*' is killed."
  (let ((others
         (seq-filter
          (lambda (b)
            (and (not (eq b (current-buffer)))
                 (with-current-buffer b
                   (derived-mode-p 'nnus-server-mode))))
          (buffer-list))))
    (unless others
      (remove-hook 'nnus-ipc-event-functions
                   #'nnus-server--handle-event))))

(defvar-keymap nnus-server-mode-map
  :doc "Keymap for `nnus-server-mode'."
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
  "RET" #'nnus-server-read-server
  "SPC" #'nnus-server-read-server-in-server-buffer
  "G" #'nnus-server-read-ephemeral-search-group
  "<mouse-2>" #'nnus-server-pick-server
  "n" #'nnus-server-next-server
  "p" #'nnus-server-prev-server
  "O" #'nnus-server-open-server
  "M-o" #'nnus-server-open-all-servers
  "C" #'nnus-server-close-server
  "M-c" #'nnus-server-close-all-servers
  "D" #'nnus-server-deny-server
  "L" #'nnus-server-offline-server
  "R" #'nnus-server-remove-denials
  "J a" #'nnus-agent-add-server
  "J r" #'nnus-agent-remove-server
  "J j" #'nnus-agent-toggle-plugged
  "S" #'nnus-server-show-server
  "l" #'nnus-server-list-servers
  "g" #'nnus-server-regenerate-server
  "s" #'nnus-server-scan-server
  "z" #'nnus-server-compact-server
  "a" #'nnus-server-add-server
  "e" #'nnus-server-edit-server
  "c" #'nnus-server-copy-server
  "k" #'nnus-server-kill-server
  "y" #'nnus-server-yank-server
  "q" #'nnus-server-exit
  "C-c C-b" #'nnus-bug
  "C-c TAB" #'nnus-info-find-node)

;;;###autoload
(define-derived-mode nnus-server-mode textui-mode "nnus-Server"
  "Major mode for managing nnus upstream servers."
  (setq-local truncate-lines t)
  (setq-local cursor-type 'bar)
  (nnus-render-activate-theme-sync)
  (nnus-server--sync-header-line)
  (setq-local nnus-window-capture-anchor-function
              #'nnus-server--capture-anchor)
  (setq-local nnus-window-restore-anchor-function
              #'nnus-server--restore-anchor)
  (add-hook 'nnus-ipc-event-functions #'nnus-server--handle-event)
  (add-hook 'kill-buffer-hook #'nnus-server--on-kill nil t))

;;;; `*nnus-browse*' two-phase paginated block widget

(defun nnus-browse--rows-layout (_widget width)
  "Lay out one browse page as plain text and spans for WIDTH."
  (let* ((rows nnus-browse--rows)
         (w (max 44 width))
         (parts nil)
         (spans nil)
         (offset 0)
         (idx 0))
    (if (null rows)
        (progn
          (setq nnus-browse--pending-spans nil)
          "  (No matching groups on this server)\n")
      (let* ((desc-on (>= w 64))
             (name-col 15)
             (desc-col (if desc-on
                           (min (+ name-col 38)
                                (max (+ name-col 20)
                                     (/ (* w 60) 100)))
                         w))
             (name-max (max 10 (- desc-col name-col 1)))
             (desc-max (if desc-on (max 8 (- w desc-col 1)) 0))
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
                 (has-desc (and desc-on (stringp desc)
                                (not (string-empty-p desc))))
                 (prefix (format "%s [%s] %8d " flag st-ch cnt))
                 (fit-name (nnus-window-fit-width name name-max))
                 (fit-desc (and has-desc
                                (nnus-window-fit-width
                                 desc desc-max)))
                 (gap (if has-desc
                          (make-string
                           (max 1 (1+ (- col-span
                                         (nnus-window-str-width
                                          fit-name))))
                           ?\s)
                        ""))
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

;;;; `*nnus-browse*' pagination, navigation, and actions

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
                           (get-buffer nnus-server-buffer-name))
                      (get-buffer nnus-group-buffer-name))))
      (when (buffer-live-p target)
        (let ((win (nnus-window-display-in-role target nil)))
          (select-window win))))
    (when (buffer-live-p bbuf)
      (kill-buffer bbuf))))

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

;;;; Group buffer entry points (`^', `B', `A A', `F', `b')

;;;###autoload
(defun nnus-group-enter-server-mode ()
  "Open the `*nnus-server*' server management buffer."
  (interactive)
  (nnus-ipc-ensure-connection)
  (let* ((rows (nnus-server--query-rows))
         (buf (nnus-window-open-role
               'server nnus-server-buffer-name
               #'nnus-server-mode #'nnus-server--render nil)))
    (with-current-buffer buf
      (setq nnus-server--status nil)
      (nnus-server--set-rows rows))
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
          (def-port (cond
                     ((equal tl "implicit") "563")
                     ((member h '("127.0.0.1" "localhost")) "1119")
                     (t "119")))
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

;;;###autoload
(defun nnus-group-list-active (&optional refresh)
  "Browse active groups from a configured server in `*nnus-browse*'.
With prefix argument REFRESH, re-fetch `LIST ACTIVE' from the server."
  (interactive "P")
  (nnus-ipc-ensure-connection)
  (let* ((rows (seq-filter
                (lambda (r)
                  (and (not (equal (nnus-server--row-kind r) "local"))
                       (not (nnus-server--row-ephemeral-p r))))
                (nnus-server--query-rows)))
         (target
          (cond
           ((null rows)
            (user-error "No upstream servers configured"))
           ((= (length rows) 1)
            (car rows))
           (t
            (let* ((names (mapcar #'nnus-server--row-name rows))
                   (choice (completing-read "Browse server: "
                                            names nil t)))
              (seq-find (lambda (r)
                          (equal (nnus-server--row-name r) choice))
                        rows))))))
    (nnus-browse-open (nnus-server--row-sid target)
                      nil (and refresh t) 'group)))

;;;###autoload
(defun nnus-group-find-new-groups ()
  "Scan non-denied permanent NNTP and IMAP servers for new groups.
Starts non-blocking background active-list refresh jobs per server
and refreshes open views as completion events arrive."
  (interactive)
  (nnus-ipc-ensure-connection)
  (let* ((rows (nnus-server--query-rows))
         (checked 0)
         (jobs nil))
    (dolist (row rows)
      (when (and (member (nnus-server--row-kind row) '("nntp" "imap"))
                 (not (nnus-server--row-ephemeral-p row))
                 (not (equal (nnus-server--row-state row) "denied")))
        (let* ((res (car (nnus-ipc-call
                          "server.browse"
                          (list :server_id (nnus-server--row-sid row)
                                :limit 1
                                :refresh t))))
               (job (plist-get res :job)))
          (setq checked (1+ checked))
          (when job
            (push job jobs)))))
    (setq jobs (nreverse jobs))
    (if (and jobs (nnus-ipc-should-wait-p t nil))
        (let ((wait (nnus-ipc-wait-jobs
                     jobs nil "Scanning servers for new groups")))
          (when (eq (plist-get wait :status) 'done)
            (message "Scanned %d server%s for new groups (use A A)"
                     checked (if (= checked 1) "" "s"))))
      (message
       "Scanning %d server%s for new groups in background..."
       checked (if (= checked 1) "" "s")))))

(defun nnus-server--kill-bogus-gids (gids)
  "Mark bogus group IDs GIDS as killed via `group.kill'."
  (let* ((res (car (nnus-ipc-call
                    "group.kill"
                    (list :targets (vconcat gids)))))
         (killed (plist-get res :killed))
         (n (if (vectorp killed) (length killed) 0)))
    (when-let* ((gbuf (get-buffer nnus-group-buffer-name)))
      (when (buffer-live-p gbuf)
        (with-current-buffer gbuf
          (nnus-group-remove-killed-rows killed))))
    (message "Killed %d bogus group%s" n (if (= n 1) "" "s"))))

(defun nnus-server--prompt-kill-bogus
    (gids names &optional defer-retries)
  "Prompt to kill bogus GIDS with display NAMES.
When DEFER-RETRIES is a positive integer and a minibuffer is active,
defer briefly via an idle timer before falling back to a message."
  (if (active-minibuffer-window)
      (if (and (integerp defer-retries) (> defer-retries 0))
          (run-with-idle-timer
           0.3 nil #'nnus-server--prompt-kill-bogus
           gids names (1- defer-retries))
        (message
         "Found %d bogus group%s (%s); press b in *nnus-group* to kill"
         (length gids)
         (if (= (length gids) 1) "" "s")
         (string-join (seq-take names 3) ", ")))
    (if (y-or-n-p
         (format "Kill %d bogus group%s (%s)? "
                 (length gids)
                 (if (= (length gids) 1) "" "s")
                 (string-join (seq-take names 3) ", ")))
        (nnus-server--kill-bogus-gids gids)
      (message "Found %d bogus group%s (unchanged)"
               (length gids)
               (if (= (length gids) 1) "" "s")))))

(defun nnus-server--finish-bogus-check (bogus)
  "Apply `nnus-server-bogus-confirm-policy' to BOGUS result vector."
  (when-let* ((gbuf (get-buffer nnus-group-buffer-name)))
    (when (buffer-live-p gbuf)
      (with-current-buffer gbuf
        (nnus-group-set-status nil "checking bogus groups..."))))
  (let ((count (if (vectorp bogus) (length bogus) 0)))
    (if (zerop count)
        (message "No bogus subscribed groups found")
      (let ((gids (cl-loop for i below count
                           collect (aref (aref bogus i) 0)))
            (names (cl-loop for i below count
                            collect (aref (aref bogus i) 2))))
        (pcase nnus-server-bogus-confirm-policy
          ('auto-kill
           (nnus-server--kill-bogus-gids gids))
          ('report
           (message "Found %d bogus group%s: %s"
                    count (if (= count 1) "" "s")
                    (string-join (seq-take names 5) ", ")))
          ('always
           (nnus-server--prompt-kill-bogus gids names 10))
          (_
           (let ((gbuf (get-buffer nnus-group-buffer-name)))
             (if (and gbuf
                      (eq (window-buffer (selected-window)) gbuf)
                      (not (active-minibuffer-window)))
                 (nnus-server--prompt-kill-bogus gids names)
               (message
                "Found %d bogus group%s (%s); press b in *nnus-group*"
                count (if (= count 1) "" "s")
                (string-join (seq-take names 3) ", "))))))))))

;;;###autoload
(defun nnus-group-check-bogus-groups (&optional force-refresh)
  "Check subscribed groups for bogus or removed server entries.
Reuses cached server active lists fresher than
`nnus-server-bogus-cache-seconds' unless prefix argument
FORCE-REFRESH is non-nil (in which case stale servers refresh via
non-blocking background jobs).  Confirmation behavior is controlled
by `nnus-server-bogus-confirm-policy'."
  (interactive "P")
  (nnus-ipc-ensure-connection)
  (let* ((params (if force-refresh
                     (list :refresh t :kill :false)
                   (list :refresh :false
                         :max_cache_age_secs
                         (max 0 nnus-server-bogus-cache-seconds)
                         :kill :false)))
         (res (car (nnus-ipc-call "group.bogus" params)))
         (jobs (plist-get res :jobs)))
    (if (and (vectorp jobs) (> (length jobs) 0))
        (if (nnus-ipc-should-wait-p t nil)
            (let ((wait (nnus-ipc-wait-jobs
                         jobs nil "Checking bogus groups")))
              (when (eq (plist-get wait :status) 'done)
                (let ((local (car (nnus-ipc-call
                                   "group.bogus"
                                   '(:refresh :false :kill :false)))))
                  (nnus-server--finish-bogus-check
                   (plist-get local :bogus)))))
          (when-let* ((gbuf (get-buffer nnus-group-buffer-name)))
            (when (buffer-live-p gbuf)
              (with-current-buffer gbuf
                (nnus-group-set-status "checking bogus groups..."))))
          (nnus-ipc-on-jobs-done
           jobs
           (lambda (_results)
             (when (nnus-ipc-connected-p)
               (let ((local (car (nnus-ipc-call
                                  "group.bogus"
                                  '(:refresh :false :kill :false)))))
                 (nnus-server--finish-bogus-check
                  (plist-get local :bogus))))))
          (message "Checking bogus groups in background..."))
      (nnus-server--finish-bogus-check (plist-get res :bogus)))))

(provide 'nnus-server)
;;; nnus-server.el ends here
