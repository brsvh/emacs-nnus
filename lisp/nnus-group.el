;;; nnus-group.el --- Group buffer for nnus -*- lexical-binding: t; -*-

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

;; Major mode and TextUI block-widget view for `*nnus-group*'.
;; Supports pure-cursor navigation, composable group-set listing
;; operations (`A p', `A f', `A /'), cached/refreshed group
;; descriptions, live `sync.now' and `group.counts' event updates,
;; and window-restoring session lifecycle commands.

;;; Code:

(require 'cl-lib)
(require 'info)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(defconst nnus-group-buffer-name "*nnus-group*"
  "Name of the nnus group list buffer.")

(defcustom nnus-group-default-level 5
  "Default maximum subscription level listed in `*nnus-group*'."
  :type 'integer
  :group 'nnus)

(defcustom nnus-group-show-descriptions t
  "When non-nil, display group descriptions when window width allows."
  :type 'boolean
  :group 'nnus)

(defvar-local nnus-group--rows nil
  "List of positional group row vectors currently displayed.")

(defvar-local nnus-group--index nil
  "Hash table mapping `gid' to its mutable row vector.")

(defvar-local nnus-group--status nil
  "Optional transient sync or job status string for the header.")

(defvar-local nnus-group--filter-label "subscribed"
  "Short label describing the active group listing filter.")

(defvar-local nnus-group--last-query nil
  "Plist of arguments used to populate the current group list.")

(defvar-local nnus-group--spacer-cache nil
  "Cached aligned spacer strings keyed by `(WIDTH . SHOW-DESC)'.")

(defvar nnus-group--symbolic-arg nil
  "Symbolic prefix argument set by `nnus-symbolic-argument'.")

(defsubst nnus-group--row-gid (row)
  "Return the integer group ID from positional ROW."
  (aref row 0))

(defsubst nnus-group--row-level (row)
  "Return the subscription level (1..9) from positional ROW."
  (aref row 1))

(defsubst nnus-group--row-unread (row)
  "Return the unread article count from positional ROW."
  (aref row 2))

(defsubst nnus-group--row-ticked (row)
  "Return the ticked article count from positional ROW."
  (aref row 3))

(defsubst nnus-group--row-total (row)
  "Return the total article count from positional ROW."
  (aref row 4))

(defsubst nnus-group--row-name (row)
  "Return the newsgroup name string from positional ROW."
  (aref row 5))

(defsubst nnus-group--row-status (row)
  "Return the posting status string from positional ROW, or nil."
  (aref row 6))

(defsubst nnus-group--row-desc (row)
  "Return the cached description string from positional ROW, or nil."
  (aref row 10))

(defun nnus-group--spacer (col)
  "Return a display-aligned spacer advancing to column COL."
  (propertize " " 'display `(space :align-to ,col)))

(defun nnus-group--layout-metrics (width show-desc)
  "Return cached column metrics plist for WIDTH and SHOW-DESC."
  (let ((key (cons width (and show-desc t))))
    (if (equal (car nnus-group--spacer-cache) key)
        (cdr nnus-group--spacer-cache)
      (let* ((desc-on (and show-desc (>= width 56)))
             (name-col 13)
             (desc-col (if desc-on
                           (min (+ name-col 34)
                                (max (+ name-col 18)
                                     (/ (* width 58) 100)))
                         width))
             (name-max (max 8 (- desc-col name-col 1)))
             (desc-max (if desc-on (max 8 (- width desc-col 1)) 0))
             (metrics
              (list :sp-count (nnus-group--spacer 4)
                    :sp-name (nnus-group--spacer name-col)
                    :sp-desc (and desc-on
                                  (nnus-group--spacer desc-col))
                    :name-max name-max
                    :desc-max desc-max
                    :desc-on desc-on)))
        (setq nnus-group--spacer-cache (cons key metrics))
        metrics))))

(defun nnus-group--name-face (row)
  "Return the semantic face for group ROW."
  (let ((level (nnus-group--row-level row))
        (unread (nnus-group--row-unread row))
        (ticked (nnus-group--row-ticked row))
        (total (nnus-group--row-total row)))
    (cond
     ((>= level 9) 'nnus-group-killed)
     ((= level 8) 'nnus-group-zombie)
     ((>= level 6) 'nnus-group-unsubscribed)
     ((> ticked 0) 'nnus-group-ticked)
     ((> unread 0) 'nnus-group-unread)
     ((= total 0) 'nnus-group-empty)
     (t 'nnus-group-read))))

(defun nnus-group--status-char (status)
  "Return a single-character posting flag for STATUS."
  (if (and (stringp status) (> (length status) 0))
      (substring status 0 1)
    " "))

(defun nnus-group--format-row (row metrics)
  "Format positional group ROW using column METRICS."
  (let* ((gid (nnus-group--row-gid row))
         (level (nnus-group--row-level row))
         (unread (nnus-group--row-unread row))
         (ticked (nnus-group--row-ticked row))
         (name (nnus-group--row-name row))
         (status (nnus-group--status-char
                  (nnus-group--row-status row)))
         (desc (nnus-group--row-desc row))
         (mark (if (> ticked 0)
                   (propertize "*" 'face 'nnus-group-ticked)
                 " "))
         (lvl (propertize (number-to-string level)
                          'face 'nnus-group-level))
         (flg (propertize status 'face 'nnus-group-status))
         (cnt (propertize (format "%6d:" unread)
                          'face (if (> unread 0)
                                    'nnus-group-count
                                  'nnus-group-count-zero)))
         (nm (propertize
              (truncate-string-to-width
               name (plist-get metrics :name-max) nil nil t)
              'face (nnus-group--name-face row)))
         (tail
          (if (and (plist-get metrics :desc-on)
                   (stringp desc)
                   (not (string-empty-p desc)))
              (concat
               (plist-get metrics :sp-desc)
               (propertize
                (truncate-string-to-width
                 desc (plist-get metrics :desc-max) nil nil t)
                'face 'nnus-group-description))
            ""))
         (line (concat mark lvl flg
                       (plist-get metrics :sp-count)
                       cnt
                       (plist-get metrics :sp-name)
                       nm tail "\n")))
    (add-text-properties 0 (length line)
                         (list 'nnus-gid gid
                               'read-only t
                               'front-sticky t
                               'mouse-face 'highlight
                               'follow-link t)
                         line)
    line))

(defun nnus-group--newline-layout (_widget _width)
  "Return a single read-only newline separator for TextUI."
  (propertize "\n" 'read-only t 'front-sticky t))

(defun nnus-group--block-delete (widget)
  "Clean up markers owned by block WIDGET."
  (dolist (key '(:from :to))
    (let ((marker (widget-get widget key)))
      (when (markerp marker)
        (set-marker marker nil)))))

(defun nnus-group--block-attach (widget from to)
  "Attach block WIDGET to existing buffer span FROM..TO."
  (widget-put widget :from (copy-marker from))
  (widget-put widget :to (copy-marker to))
  (widget-put widget :delete #'nnus-group--block-delete))

(define-widget 'nnus-group-newline 'default
  "Single newline separator block widget."
  :textui-layout #'nnus-group--newline-layout
  :textui-attach #'nnus-group--block-attach)

(defun nnus-group--rows-layout (widget width)
  "Format all group rows for WIDGET at column WIDTH."
  (let* ((rows (widget-get widget :rows))
         (show-desc (widget-get widget :show-desc))
         (metrics (nnus-group--layout-metrics (max 24 width)
                                              show-desc)))
    (if (null rows)
        (propertize
         "  (No groups shown.  Press L to list all groups.)\n"
         'face 'nnus-group-empty
         'read-only t
         'front-sticky t)
      (mapconcat (lambda (row)
                   (nnus-group--format-row row metrics))
                 rows
                 ""))))

(define-widget 'nnus-group-rows 'default
  "Top-level block widget rendering `*nnus-group*' rows."
  :textui-layout #'nnus-group--rows-layout
  :textui-attach #'nnus-group--block-attach)

(defun nnus-group--header-text ()
  "Build the single-line header string for `*nnus-group*'."
  (let* ((count (length nnus-group--rows))
         (unread (cl-loop for row in nnus-group--rows
                          sum (nnus-group--row-unread row)))
         (title (propertize "Groups" 'face 'nnus-header))
         (meta (propertize
                (format "  [%s: %d, %d unread]%s"
                        (or nnus-group--filter-label "subscribed")
                        count
                        unread
                        (if (and nnus-group--status
                                 (not (string-empty-p
                                       nnus-group--status)))
                            (format "  %s" nnus-group--status)
                          ""))
                'face 'nnus-header-status)))
    (concat title meta)))

(defun nnus-group--render (_width)
  "Render `*nnus-group*' as a TextUI top-level frame list."
  (list
   (list :type :text
         :value (nnus-group--header-text)
         :wrap 'greedy
         :align 'left)
   (list :type 'nnus-group-newline)
   (list :type 'nnus-group-rows
         :rows nnus-group--rows
         :show-desc nnus-group-show-descriptions)))

(defun nnus-group--rebuild-index (rows)
  "Build a `gid' hash table index over ROWS."
  (let ((tbl (make-hash-table :test 'eql :size (max 16 (length rows)))))
    (dolist (row rows)
      (puthash (nnus-group--row-gid row) row tbl))
    tbl))

(defun nnus-group--gid-at-point ()
  "Return the group ID at point, or nil if not on a group row."
  (get-text-property (line-beginning-position) 'nnus-gid))

(defun nnus-group--row-at-point ()
  "Return the group row vector at point, or nil."
  (when-let* ((gid (nnus-group--gid-at-point)))
    (and nnus-group--index (gethash gid nnus-group--index))))

(defun nnus-group--goto-gid (gid)
  "Move point to the line carrying `nnus-gid' GID.
Returns non-nil when found."
  (when gid
    (let ((pos (text-property-any (point-min) (point-max)
                                  'nnus-gid gid)))
      (when pos
        (goto-char pos)
        (beginning-of-line)
        t))))

(defun nnus-group--goto-first-row ()
  "Move point to the first group row if any exists."
  (let ((pos (next-single-property-change (point-min) 'nnus-gid)))
    (cond
     ((get-text-property (point-min) 'nnus-gid)
      (goto-char (point-min)))
     ((and pos (get-text-property pos 'nnus-gid))
      (goto-char pos)
      (beginning-of-line)))))

(defun nnus-group--set-rows (rows &optional label query keep-gid)
  "Replace displayed ROWS in `*nnus-group*' and refresh synchronously.
LABEL updates the header filter label, QUERY records the reload
spec, and KEEP-GID restores point to that group when present."
  (let ((target (or keep-gid (nnus-group--gid-at-point))))
    (setq nnus-group--rows rows
          nnus-group--index (nnus-group--rebuild-index rows))
    (when label
      (setq nnus-group--filter-label label))
    (when query
      (setq nnus-group--last-query query))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (unless (nnus-group--goto-gid target)
      (nnus-group--goto-first-row))))

(defun nnus-group--query-rows (params &optional name-rx desc-rx)
  "Call `group.list' with PARAMS and optional NAME-RX / DESC-RX.
Returns a list of mutable positional group row vectors."
  (let* ((res (car (nnus-ipc-call "group.list" params)))
         (raw (plist-get res :rows))
         (rows (if (vectorp raw) (append raw nil) raw)))
    (cl-loop for row in rows
             for name = (nnus-group--row-name row)
             for desc = (or (nnus-group--row-desc row) "")
             when (and (or (null name-rx)
                           (string-match-p name-rx name))
                       (or (null desc-rx)
                           (string-match-p desc-rx name)
                           (string-match-p desc-rx desc)))
             collect row)))

(defun nnus-group--combine-rows (op other)
  "Combine `nnus-group--rows' with OTHER using set operator OP.
OP is one of `plus' (union), `flush' (difference), or `limit'
\(intersection)."
  (let ((other-ids (make-hash-table :test 'eql)))
    (dolist (row other)
      (puthash (nnus-group--row-gid row) t other-ids))
    (pcase op
      ('plus
       (let ((have (make-hash-table :test 'eql))
             (added nil))
         (dolist (row nnus-group--rows)
           (puthash (nnus-group--row-gid row) t have))
         (dolist (row other)
           (unless (gethash (nnus-group--row-gid row) have)
             (push row added)))
         (append nnus-group--rows (nreverse added))))
      ('flush
       (seq-remove (lambda (row)
                     (gethash (nnus-group--row-gid row) other-ids))
                   nnus-group--rows))
      ('limit
       (seq-filter (lambda (row)
                     (gethash (nnus-group--row-gid row) other-ids))
                   nnus-group--rows))
      (_ other))))

(defun nnus-group--subkey-query (key &optional arg)
  "Query group rows corresponding to listing subkey KEY with ARG."
  (let ((lvl (if arg
                 (prefix-numeric-value arg)
               nnus-group-default-level)))
    (pcase key
      (?!
       (nnus-group--query-rows
        '(:min_level 1 :max_level 9 :ticked_only t :with_desc t)))
      (??
       (nnus-group--query-rows
        '(:min_level 1 :max_level 9 :dormant_only t :with_desc t)))
      (?c
       (seq-filter
        (lambda (r) (> (nnus-group--row-total r) 0))
        (nnus-group--query-rows
         '(:min_level 1 :max_level 9 :with_desc t))))
      (?l
       (let ((target (if arg
                         (prefix-numeric-value arg)
                       (read-number "List level (1-9): " 3))))
         (nnus-group--query-rows
          (list :min_level target :max_level target :with_desc t))))
      (?M
       (let ((rx (read-regexp "Match all groups (regexp): ")))
         (nnus-group--query-rows
          '(:min_level 1 :max_level 9 :with_desc t) rx)))
      (?m
       (let ((rx (read-regexp "Match unread groups (regexp): ")))
         (nnus-group--query-rows
          '(:min_level 1 :max_level 9 :unread_only t :with_desc t)
          rx)))
      (?A
       (nnus-group--query-rows
        '(:min_level 1 :max_level 8 :with_desc t)))
      (?u
       (nnus-group--query-rows
        (list :min_level 1 :max_level lvl :with_desc t)))
      (?s
       (nnus-group--query-rows
        (list :min_level 1 :max_level lvl
              :unread_only t :with_desc t)))
      (?z
       (nnus-group--query-rows
        '(:min_level 8 :max_level 8 :with_desc t)))
      (?k
       (nnus-group--query-rows
        '(:min_level 9 :max_level 9 :with_desc t)))
      (_ (user-error "Unknown group listing selector: %c" key)))))

(defun nnus-group--apply-set-op (op &optional arg)
  "Apply set combiner OP (`plus', `flush', or `limit') with ARG."
  (let* ((keys (this-command-keys-vector))
         (subkey (aref keys (1- (length keys))))
         (other (nnus-group--subkey-query subkey arg))
         (next (nnus-group--combine-rows op other)))
    (nnus-group--set-rows
     next (format "%s:%c" op subkey))))

;;;; Pure-cursor navigation commands

(defun nnus-group--row-index (gid)
  "Return the zero-based index of GID in `nnus-group--rows', or nil."
  (cl-position gid nnus-group--rows
               :key #'nnus-group--row-gid
               :test #'eql))

(defun nnus-group--move-matching (n pred)
  "Move cursor by N rows satisfying PRED without entering any group.
Returns non-nil when point moved."
  (let* ((rows nnus-group--rows)
         (len (length rows)))
    (when (> len 0)
      (let* ((dir (if (< n 0) -1 1))
             (steps (abs n))
             (cur (nnus-group--row-index (nnus-group--gid-at-point)))
             (idx (cond
                   (cur cur)
                   ((> dir 0) -1)
                   (t len)))
             (found nil))
        (while (and (> steps 0)
                    (progn
                      (setq idx (+ idx dir))
                      (and (>= idx 0) (< idx len))))
          (when (funcall pred (nth idx rows))
            (setq found idx
                  steps (1- steps))))
        (if found
            (nnus-group--goto-gid
             (nnus-group--row-gid (nth found rows)))
          (message "No more matching groups")
          nil)))))

(defun nnus-group-next-group (&optional n)
  "Move cursor to the Nth next group without entering it."
  (interactive "p")
  (nnus-group--move-matching (or n 1) #'identity))

(defun nnus-group-prev-group (&optional n)
  "Move cursor to the Nth previous group without entering it."
  (interactive "p")
  (nnus-group--move-matching (- (or n 1)) #'identity))

(defun nnus-group-next-unread-group (&optional n)
  "Move cursor to the Nth next unread group without entering it."
  (interactive "p")
  (nnus-group--move-matching
   (or n 1) (lambda (r) (> (nnus-group--row-unread r) 0))))

(defun nnus-group-prev-unread-group (&optional n)
  "Move cursor to the Nth previous unread group without entering it."
  (interactive "p")
  (nnus-group--move-matching
   (- (or n 1)) (lambda (r) (> (nnus-group--row-unread r) 0))))

(defun nnus-group-next-unread-group-same-level (&optional n)
  "Move cursor to the Nth next unread group at the current level."
  (interactive "p")
  (let* ((cur (nnus-group--row-at-point))
         (lvl (and cur (nnus-group--row-level cur))))
    (unless lvl
      (user-error "No group on current line"))
    (nnus-group--move-matching
     (or n 1)
     (lambda (r)
       (and (> (nnus-group--row-unread r) 0)
            (= (nnus-group--row-level r) lvl))))))

(defun nnus-group-prev-unread-group-same-level (&optional n)
  "Move cursor to the Nth previous unread group at the current level."
  (interactive "p")
  (let* ((cur (nnus-group--row-at-point))
         (lvl (and cur (nnus-group--row-level cur))))
    (unless lvl
      (user-error "No group on current line"))
    (nnus-group--move-matching
     (- (or n 1))
     (lambda (r)
       (and (> (nnus-group--row-unread r) 0)
            (= (nnus-group--row-level r) lvl))))))

(defun nnus-group-first-unread-group ()
  "Move cursor to the first displayed group with unread articles."
  (interactive)
  (let ((row (seq-find (lambda (r) (> (nnus-group--row-unread r) 0))
                       nnus-group--rows)))
    (if row
        (nnus-group--goto-gid (nnus-group--row-gid row))
      (message "No unread groups"))))

(defun nnus-group-best-unread-group ()
  "Move cursor to the highest-priority (lowest-level) unread group."
  (interactive)
  (let ((best nil))
    (dolist (row nnus-group--rows)
      (when (> (nnus-group--row-unread row) 0)
        (when (or (null best)
                  (< (nnus-group--row-level row)
                     (nnus-group--row-level best)))
          (setq best row))))
    (if best
        (nnus-group--goto-gid (nnus-group--row-gid best))
      (message "No unread groups"))))

(defun nnus-group-jump-to-group (group)
  "Move cursor to newsgroup GROUP, adding it to the list if needed."
  (interactive
   (let* ((all (nnus-group--query-rows
                '(:min_level 1 :max_level 9 :with_desc t)))
          (names (mapcar #'nnus-group--row-name all)))
     (list (completing-read "Jump to group: " names nil t))))
  (let ((found (seq-find (lambda (r)
                           (equal (nnus-group--row-name r) group))
                         nnus-group--rows)))
    (unless found
      (let* ((all (nnus-group--query-rows
                   '(:min_level 1 :max_level 9 :with_desc t)))
             (row (seq-find (lambda (r)
                              (equal (nnus-group--row-name r) group))
                            all)))
        (unless row
          (user-error "No such group: %s" group))
        (setq found row)
        (nnus-group--set-rows
         (append nnus-group--rows (list row))
         nil nil (nnus-group--row-gid row))))
    (nnus-group--goto-gid (nnus-group--row-gid found))))

;;;; Read-only listing commands

(defun nnus-group-list-groups (&optional level)
  "List subscribed groups with unread articles up to LEVEL."
  (interactive "P")
  (let* ((max-lvl (if level
                      (prefix-numeric-value level)
                    nnus-group-default-level))
         (params (list :min_level 1
                       :max_level max-lvl
                       :unread_only t
                       :with_desc t))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows
     rows (format "unread <=%d" max-lvl) (list :params params))))

(defun nnus-group-list-all-groups (&optional level)
  "List all groups with level up to LEVEL, including read groups."
  (interactive "P")
  (let* ((max-lvl (if level
                      (prefix-numeric-value level)
                    nnus-group-default-level))
         (params (list :min_level 1
                       :max_level max-lvl
                       :with_desc t))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows
     rows (format "all <=%d" max-lvl) (list :params params))))

(defun nnus-group-list-level (level &optional all)
  "List groups at subscription LEVEL.
With prefix argument ALL, include groups with zero unread articles."
  (interactive
   (list (read-number "List groups on level (1-9): " 3)
         current-prefix-arg))
  (let* ((params (if all
                     (list :min_level level :max_level level
                           :with_desc t)
                   (list :min_level level :max_level level
                         :unread_only t :with_desc t)))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows
     rows (format "level %d" level) (list :params params))))

(defun nnus-group-list-matching (regexp)
  "List groups with unread articles whose names match REGEXP."
  (interactive "sList unread groups matching regexp: ")
  (let* ((params '(:min_level 1 :max_level 9
                              :unread_only t :with_desc t))
         (rows (nnus-group--query-rows params regexp)))
    (nnus-group--set-rows
     rows (format "match /%s/" regexp)
     (list :params params :name-rx regexp))))

(defun nnus-group-list-all-matching (regexp)
  "List all groups whose names match REGEXP."
  (interactive "sList all groups matching regexp: ")
  (let* ((params '(:min_level 1 :max_level 9 :with_desc t))
         (rows (nnus-group--query-rows params regexp)))
    (nnus-group--set-rows
     rows (format "all /%s/" regexp)
     (list :params params :name-rx regexp))))

(defun nnus-group-apropos (regexp)
  "List all groups whose names match REGEXP."
  (interactive "sGroup apropos (regexp): ")
  (nnus-group-list-all-matching regexp))

(defun nnus-group-description-apropos (regexp)
  "List groups whose names or descriptions match REGEXP."
  (interactive "sGroup description apropos (regexp): ")
  (let* ((params '(:min_level 1 :max_level 9 :with_desc t))
         (rows (nnus-group--query-rows params nil regexp)))
    (nnus-group--set-rows
     rows (format "desc /%s/" regexp)
     (list :params params :desc-rx regexp))))

(defun nnus-group-list-zombies ()
  "List all zombie newsgroups (level 8)."
  (interactive)
  (let* ((params '(:min_level 8 :max_level 8 :with_desc t))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows rows "zombies" (list :params params))))

(defun nnus-group-list-killed ()
  "List all killed newsgroups (level 9)."
  (interactive)
  (let* ((params '(:min_level 9 :max_level 9 :with_desc t))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows rows "killed" (list :params params))))

(defun nnus-group-list-ticked ()
  "List all groups containing ticked articles."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :ticked_only t :with_desc t))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows rows "ticked" (list :params params))))

(defun nnus-group-list-dormant ()
  "List all groups containing dormant articles."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :dormant_only t :with_desc t))
         (rows (nnus-group--query-rows params)))
    (nnus-group--set-rows rows "dormant" (list :params params))))

(defun nnus-group-list-plus (&optional arg)
  "Add groups matching the final key to the current group list.
Optional prefix ARG is forwarded to level-based selectors."
  (interactive "P")
  (nnus-group--apply-set-op 'plus arg))

(defun nnus-group-list-flush (&optional arg)
  "Remove groups matching the final key from the current group list.
Optional prefix ARG is forwarded to level-based selectors."
  (interactive "P")
  (nnus-group--apply-set-op 'flush arg))

(defun nnus-group-list-limit (&optional arg)
  "Limit the current group list to groups matching the final key.
Optional prefix ARG is forwarded to level-based selectors."
  (interactive "P")
  (nnus-group--apply-set-op 'limit arg))

;;;; Descriptions, help, and selection

(defun nnus-group-describe-group (&optional refresh)
  "Display the description of the group at point.
With prefix argument REFRESH, re-fetch descriptions from the server."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let* ((gid (nnus-group--row-gid row))
           (name (nnus-group--row-name row))
           (res (car (nnus-ipc-call
                      "group.describe"
                      (list :groups (vector gid)
                            :refresh (if refresh t :false)))))
           (rows (plist-get res :rows))
           (entry (and (vectorp rows) (> (length rows) 0)
                       (aref rows 0)))
           (desc (and entry (aref entry 1))))
      (when (stringp desc)
        (aset row 10 desc)
        (nnus-window-request-refresh (current-buffer) 0.01))
      (message "%s: %s" name (or desc "(no description)")))))

(defun nnus-group-describe-all-groups (&optional refresh)
  "Fetch descriptions for all groups and display them.
With prefix argument REFRESH, force a server `LIST NEWSGROUPS' query."
  (interactive "P")
  (let* ((res (car (nnus-ipc-call
                    "group.describe"
                    (list :groups "all"
                          :refresh (if refresh t :false)))))
         (rows (plist-get res :rows))
         (updated 0))
    (when (vectorp rows)
      (dotimes (i (length rows))
        (let* ((entry (aref rows i))
               (gid (aref entry 0))
               (desc (aref entry 1))
               (row (and nnus-group--index
                         (gethash gid nnus-group--index))))
          (when (and row (stringp desc))
            (aset row 10 desc)
            (setq updated (1+ updated))))))
    (setq nnus-group-show-descriptions t)
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Updated %d group description%s"
             updated (if (= updated 1) "" "s"))))

(defun nnus-group-describe-briefly ()
  "Display a one-line summary of common group buffer commands."
  (interactive)
  (message
   "n/p:unread N/P:group l/L:list g/M-g:sync C-c C-d:desc z:suspend q:quit"))

(defun nnus-group-version ()
  "Display the nnus version string in the echo area."
  (interactive)
  (message "nnus %s" (or (bound-and-true-p nnus-version) "0.1.0")))

(defun nnus-info-find-node ()
  "Open the nnus Texinfo manual in Info."
  (interactive)
  (info "(nnus)"))

(defun nnus-bug ()
  "Display instructions for reporting a bug in nnus."
  (interactive)
  (message "Report nnus %s issues at https://github.com/brsvh/emacs-nnus"
           (or (bound-and-true-p nnus-version) "0.1.0")))

(defun nnus-symbolic-argument (char)
  "Read symbolic prefix CHAR and execute the following key command."
  (interactive "cSymbolic argument: ")
  (let* ((nnus-group--symbolic-arg char)
         (keys (read-key-sequence-vector
                (format "Symbolic (%c)- " char)))
         (cmd (key-binding keys t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (call-interactively cmd)))

(defun nnus-group-select-group ()
  "Enter the group at point (placeholder until summary view exists)."
  (interactive)
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (user-error "Summary view for `%s' is not yet implemented"
                (nnus-group--row-name row))))

(defun nnus-mouse-pick-group (event)
  "Select the newsgroup clicked by mouse EVENT."
  (interactive "e")
  (mouse-set-point event)
  (nnus-group-select-group))

;;;; Sync and session lifecycle commands

(defun nnus-group-get-new-news (&optional level)
  "Request background overview sync for subscribed groups up to LEVEL."
  (interactive "P")
  (let* ((max-lvl (if level
                      (prefix-numeric-value level)
                    nnus-group-default-level))
         (res (car (nnus-ipc-call
                    "sync.now"
                    (list :groups "all" :level_max max-lvl))))
         (job (plist-get res :job)))
    (setq nnus-group--status (format "sync job #%d" job))
    (nnus-window-request-refresh (current-buffer) 0.01)
    (message "Started sync job #%d (level <= %d)" job max-lvl)))

(defun nnus-group-get-new-news-this-group (&optional n)
  "Request background overview sync for N groups starting at point."
  (interactive "p")
  (let* ((count (max 1 (or n 1)))
         (idx (nnus-group--row-index (nnus-group--gid-at-point))))
    (unless idx
      (user-error "No group on current line"))
    (let* ((slice (cl-subseq nnus-group--rows
                             idx
                             (min (length nnus-group--rows)
                                  (+ idx count))))
           (gids (vconcat (mapcar #'nnus-group--row-gid slice)))
           (res (car (nnus-ipc-call "sync.now" (list :groups gids))))
           (job (plist-get res :job)))
      (setq nnus-group--status (format "sync job #%d" job))
      (nnus-window-request-refresh (current-buffer) 0.01)
      (message "Started sync job #%d for %d group%s"
               job (length gids) (if (= (length gids) 1) "" "s")))))

(defun nnus-group-activate-all-groups ()
  "Request background overview sync for all non-killed groups."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "sync.now"
                    '(:groups "all" :level_max 8))))
         (job (plist-get res :job)))
    (setq nnus-group--status (format "sync-all job #%d" job))
    (nnus-window-request-refresh (current-buffer) 0.01)
    (message "Started full sync job #%d" job)))

(defun nnus-group-save-newsrc ()
  "Confirm that group state is persisted continuously in SQLite WAL."
  (interactive)
  (message "nnus state is continuously persisted in SQLite WAL"))

(defun nnus-group-suspend ()
  "Suspend nnus without closing `*nnus-group*'."
  (interactive)
  (nnus-window-suspend))

(defun nnus-group-exit ()
  "Quit nnus, close all nnus buffers, and restore prior windows."
  (interactive)
  (nnus-window-quit))

(defun nnus-group-quit ()
  "Quit nnus immediately and restore prior windows."
  (interactive)
  (nnus-window-quit))

(defun nnus-group-restart ()
  "Reconnect to `nnusd' and reload the current group listing."
  (interactive)
  (nnus-ipc-reconnect)
  (let* ((query (or nnus-group--last-query
                    (list :params (list :min_level 1
                                        :max_level
                                        nnus-group-default-level
                                        :with_desc t))))
         (rows (nnus-group--query-rows
                (plist-get query :params)
                (plist-get query :name-rx)
                (plist-get query :desc-rx))))
    (nnus-group--set-rows rows nil query)
    (message "Reconnected to nnusd and reloaded %d groups"
             (length rows))))

;;;; Daemon event handling

(defun nnus-group--handle-event (topic payload)
  "Handle daemon push event TOPIC with PAYLOAD for `*nnus-group*'."
  (when-let* ((buf (get-buffer nnus-group-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (pcase topic
          ("group.counts"
           (let ((rows (plist-get payload :rows))
                 (changed nil))
             (when (and (vectorp rows) nnus-group--index)
               (dotimes (i (length rows))
                 (let* ((item (aref rows i))
                        (gid (aref item 0))
                        (row (gethash gid nnus-group--index)))
                   (when row
                     (aset row 2 (aref item 1))
                     (aset row 3 (aref item 2))
                     (aset row 4 (aref item 3))
                     (setq changed t)))))
             (when changed
               (nnus-window-request-refresh buf))))
          ("sync.progress"
           (let ((grp (or (plist-get payload :group) ""))
                 (phase (or (plist-get payload :phase) "sync"))
                 (done (or (plist-get payload :done) 0))
                 (total (or (plist-get payload :total) 0)))
             (setq nnus-group--status
                   (if (> total 0)
                       (format "%s %s (%d/%d)" phase grp done total)
                     (format "%s %s" phase grp)))
             (nnus-window-request-refresh buf)))
          ("job.state"
           (let ((state (plist-get payload :state))
                 (err (plist-get payload :error)))
             (cond
              ((equal state "done")
               (setq nnus-group--status nil)
               (nnus-window-request-refresh buf))
              ((equal state "failed")
               (setq nnus-group--status
                     (format "failed: %s" (or err "error")))
               (nnus-window-request-refresh buf))))))))))

(defun nnus-group--on-kill ()
  "Detach global event hooks when the last group buffer is killed."
  (let ((others
         (seq-filter
          (lambda (b)
            (and (not (eq b (current-buffer)))
                 (with-current-buffer b
                   (derived-mode-p 'nnus-group-mode))))
          (buffer-list))))
    (unless others
      (remove-hook 'nnus-ipc-event-functions
                   #'nnus-group--handle-event))))

;;;; Keymap and major mode

(defun nnus-group--make-set-map (cmd)
  "Build a sub-keymap binding the 11 group-set subkeys to CMD."
  (let ((map (make-sparse-keymap)))
    (dolist (key '("!" "?" "c" "l" "M" "m" "A" "u" "s" "z" "k"))
      (define-key map (kbd key) cmd))
    map))

(defvar nnus-group-mode-map
  (let ((map (make-sparse-keymap))
        (a-map (make-sparse-keymap))
        (h-map (make-sparse-keymap)))
    ;; Suppress unbound printable keys and special-mode defaults.
    (define-key map [remap self-insert-command] #'undefined)
    (define-key map (kbd "M-u") #'undefined)
    (define-key map (kbd "h") #'undefined)
    ;; Numeric prefix arguments and buffer bounds.
    (dotimes (d 10)
      (define-key map (kbd (number-to-string d)) #'digit-argument))
    (define-key map (kbd "-") #'negative-argument)
    (define-key map (kbd "<") #'beginning-of-buffer)
    (define-key map (kbd ">") #'end-of-buffer)
    (define-key map (kbd "M-i") #'nnus-symbolic-argument)
    ;; Pure-cursor movement.
    (define-key map (kbd "n") #'nnus-group-next-unread-group)
    (define-key map (kbd "p") #'nnus-group-prev-unread-group)
    (define-key map (kbd "DEL") #'nnus-group-prev-unread-group)
    (define-key map (kbd "<delete>") #'nnus-group-prev-unread-group)
    (define-key map (kbd "N") #'nnus-group-next-group)
    (define-key map (kbd "P") #'nnus-group-prev-group)
    (define-key map (kbd "M-n")
                #'nnus-group-next-unread-group-same-level)
    (define-key map (kbd "M-p")
                #'nnus-group-prev-unread-group-same-level)
    (define-key map (kbd ",") #'nnus-group-best-unread-group)
    (define-key map (kbd ".") #'nnus-group-first-unread-group)
    (define-key map (kbd "j") #'nnus-group-jump-to-group)
    ;; Read-only listing and composable set operations (`A' prefix).
    (define-key map (kbd "l") #'nnus-group-list-groups)
    (define-key map (kbd "L") #'nnus-group-list-all-groups)
    (define-key a-map (kbd "s") #'nnus-group-list-groups)
    (define-key a-map (kbd "u") #'nnus-group-list-all-groups)
    (define-key a-map (kbd "l") #'nnus-group-list-level)
    (define-key a-map (kbd "m") #'nnus-group-list-matching)
    (define-key a-map (kbd "M") #'nnus-group-list-all-matching)
    (define-key a-map (kbd "a") #'nnus-group-apropos)
    (define-key a-map (kbd "d") #'nnus-group-description-apropos)
    (define-key a-map (kbd "k") #'nnus-group-list-killed)
    (define-key a-map (kbd "z") #'nnus-group-list-zombies)
    (define-key a-map (kbd "!") #'nnus-group-list-ticked)
    (define-key a-map (kbd "?") #'nnus-group-list-dormant)
    (define-key a-map (kbd "p")
                (nnus-group--make-set-map #'nnus-group-list-plus))
    (define-key a-map (kbd "f")
                (nnus-group--make-set-map #'nnus-group-list-flush))
    (define-key a-map (kbd "/")
                (nnus-group--make-set-map #'nnus-group-list-limit))
    (define-key map (kbd "A") a-map)
    ;; Help and description commands (`H' and `C-c' control sequences).
    (define-key h-map (kbd "v") #'nnus-group-version)
    (define-key h-map (kbd "d") #'nnus-group-describe-group)
    (define-key map (kbd "H") h-map)
    (define-key map (kbd "V") #'nnus-group-version)
    (define-key map (kbd "?") #'nnus-group-describe-briefly)
    (define-key map (kbd "M-d") #'nnus-group-describe-all-groups)
    (define-key map (kbd "C-c C-d") #'nnus-group-describe-group)
    (define-key map (kbd "C-c C-a") #'nnus-group-apropos)
    (define-key map (kbd "C-c C-M-a")
                #'nnus-group-description-apropos)
    (define-key map (kbd "C-c C-l") #'nnus-group-list-killed)
    (define-key map (kbd "C-c TAB") #'nnus-info-find-node)
    (define-key map (kbd "C-c C-b") #'nnus-bug)
    ;; Sync commands (explicitly overriding special-mode `g').
    (define-key map (kbd "g") #'nnus-group-get-new-news)
    (define-key map (kbd "M-g") #'nnus-group-get-new-news-this-group)
    (define-key map (kbd "C-c M-g") #'nnus-group-activate-all-groups)
    ;; Session lifecycle commands.
    (define-key map (kbd "q") #'nnus-group-exit)
    (define-key map (kbd "Q") #'nnus-group-quit)
    (define-key map (kbd "z") #'nnus-group-suspend)
    (define-key map (kbd "s") #'nnus-group-save-newsrc)
    (define-key map (kbd "R") #'nnus-group-restart)
    ;; Group selection and mouse links.
    (define-key map (kbd "RET") #'nnus-group-select-group)
    (define-key map (kbd "SPC") #'nnus-group-select-group)
    (define-key map [mouse-2] #'nnus-mouse-pick-group)
    (define-key map [follow-link] 'mouse-face)
    map)
  "Keymap for `nnus-group-mode'.")

;;;###autoload
(define-derived-mode nnus-group-mode textui-mode "nnus-Group"
  "Major mode for browsing newsgroups and folders in nnus."
  (setq-local truncate-lines t)
  (setq-local cursor-type 'bar)
  (add-hook 'nnus-ipc-event-functions #'nnus-group--handle-event)
  (add-hook 'kill-buffer-hook #'nnus-group--on-kill nil t))

;;;###autoload
(defun nnus-group-open (&optional all-groups)
  "Connect to `nnusd' and open the `*nnus-group*' buffer.
With prefix argument ALL-GROUPS, list all groups up to
`nnus-group-default-level' including read groups."
  (interactive "P")
  (nnus-ipc-ensure-connection)
  (let* ((max-lvl nnus-group-default-level)
         (unread-params (list :min_level 1
                              :max_level max-lvl
                              :unread_only t
                              :with_desc t))
         (all-params (list :min_level 1
                           :max_level max-lvl
                           :with_desc t))
         (params (if all-groups all-params unread-params))
         (label (if all-groups
                    (format "all <=%d" max-lvl)
                  (format "unread <=%d" max-lvl)))
         (rows (nnus-group--query-rows params)))
    (when (and (null rows) (not all-groups))
      (setq params all-params
            label (format "all <=%d" max-lvl)
            rows (nnus-group--query-rows params)))
    (let ((buf (nnus-window-open-role
                'group nnus-group-buffer-name
                #'nnus-group-mode #'nnus-group--render nil)))
      (with-current-buffer buf
        (nnus-group--set-rows rows label (list :params params)))
      buf)))

(provide 'nnus-group)
;;; nnus-group.el ends here
