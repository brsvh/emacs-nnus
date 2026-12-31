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

;; Major mode (`nnus-server-mode') and TextUI block-widget view for
;; `*nnus-server*'.  Supports server open/close/deny lifecycle,
;; redacted status inspection, active-list refresh, bogus-group
;; checks, and declarative non-secret `config.toml' editing.
;;
;; Paginated remote group browsing (`*nnus-browse*') lives in the
;; companion module `nnus-browse.el', which `nnus-server' requires.

;;; Code:

(require 'cl-lib)
(require 'nnus-browse)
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

(defvar nnus-server-buffer-name "*nnus-server*"
  "Name of the nnus server list buffer.")

(defvar nnus-server-info-buffer-name "*nnus-server-info*"
  "Name of the read-only buffer showing one server definition.")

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

(defun nnus-server--format-row (row offset avail wide-p med-p name-col meta-col gtbl)
  "Format one server ROW at byte OFFSET inside AVAIL columns.
WIDE-P, MED-P, NAME-COL, META-COL, and GTBL control responsive layout.
Returns `(LINE . SPAN-VEC)'."
  (let* ((sid (nnus-server--row-sid row))
         (kind (nnus-server--row-kind row))
         (name (nnus-server--row-name row))
         (state (nnus-server--row-state row))
         (groups (nnus-server--row-groups row))
         (caps (nnus-server--caps-summary (nnus-server--row-caps row)))
         (gkey (nnus-server--state-glyph-key state))
         (glyph (nnus-render-glyph gkey gtbl))
         (st-face (nnus-server--state-face state))
         (g-face (nnus-render-glyph-face st-face gkey))
         (lead (format " %s " glyph))
         (lead-vis (+ 2 (nnus-render-glyph-cells gkey)))
         (kind-s (format "{%s}" kind))
         (pre-st (if med-p (format "%s%-7s " lead kind-s) lead))
         (pre-st-vis (if med-p
                         (+ lead-vis (max 7 (string-width kind-s)) 1)
                       lead-vis))
         (st-tok (if med-p
                     (format "(%-6s)" state)
                   (format "(%s)" (substring state 0
                                             (min 4 (length state))))))
         (prefix (concat pre-st st-tok " "))
         (pref-vis (+ pre-st-vis (string-width st-tok) 1))
         (pad1-n (if wide-p (max 1 (- name-col pref-vis)) 0))
         (pad1 (make-string pad1-n ?\s))
         (after-pad1 (+ pref-vis pad1-n))
         (show-meta (and wide-p (> (- avail meta-col) 6)
                         (> (- meta-col after-pad1) 5)))
         (name-max (max 1 (if show-meta
                              (- meta-col after-pad1 1)
                            (- avail after-pad1))))
         (fit-name (nnus-window-fit-width name name-max))
         (name-vis (nnus-window-str-width fit-name))
         (pad2-n (if show-meta
                     (max 1 (- meta-col (+ after-pad1 name-vis)))
                   0))
         (pad2 (make-string pad2-n ?\s))
         (meta-avail (if show-meta
                         (max 0 (- avail (+ after-pad1 name-vis pad2-n)))
                       0))
         (meta-str (if (string-empty-p caps)
                       (format "%d groups" groups)
                     (format "%d groups  %s" groups caps)))
         (fit-meta (if (> meta-avail 0)
                       (nnus-window-fit-width meta-str meta-avail)
                     ""))
         (line (concat prefix pad1 fit-name
                       (if (> (length fit-meta) 0)
                           (concat pad2 fit-meta)
                         "")
                       "\n"))
         (g-beg (1+ offset))
         (g-end (+ g-beg (length glyph)))
         (state-beg (+ offset (length pre-st)))
         (state-end (+ state-beg (length st-tok)))
         (name-beg (+ offset (length prefix) (length pad1)))
         (name-end (+ name-beg (length fit-name)))
         (meta-beg (if (> (length fit-meta) 0)
                       (+ name-end (length pad2))
                     name-end))
         (line-end (+ offset (length line))))
    (cons line
          (vector offset state-beg state-end
                  name-beg name-end meta-beg line-end
                  sid st-face g-beg g-end g-face))))

(defun nnus-server--rows-layout (_widget width)
  "Lay out server rows as plain text and span descriptors for WIDTH."
  (let* ((rows nnus-server--rows)
         (w (max 12 (or width 80)))
         (avail (max 8 (1- w)))
         (gtbl (nnus-render-glyph-table))
         (parts nil)
         (spans nil)
         (offset 0))
    (if (null rows)
        (progn
          (setq nnus-server--pending-spans nil)
          (concat "  "
                  (nnus-render-fit-width
                   "(No servers configured; press `a' to add one)"
                   (max 4 (- avail 2)))
                  "\n"))
      (let* ((wide-p (>= avail 52))
             (med-p (>= avail 34))
             (name-col (if wide-p 26 0))
             (meta-col (if wide-p
                           (min 54 (max 38 (/ (* avail 58) 100)))
                         0)))
        (dolist (row rows)
          (let ((res (nnus-server--format-row
                      row offset avail wide-p med-p
                      name-col meta-col gtbl)))
            (push (car res) parts)
            (push (cdr res) spans)
            (setq offset (+ offset (length (car res))))))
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
