;;; nnus-group-core.el --- Core state and widgets for nnus-group -*- lexical-binding: t; -*-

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

;; Core buffer state, customization options, TextUI block-widget
;; plumbing, header-line rendering, row-anchor navigation, IPC query
;; helpers, and daemon push event handling for `*nnus-group*'.
;;
;; Higher-level group operations live in `nnus-group-ops.el', and
;; the major mode, keymap, and peer-view entry points live in
;; `nnus-group.el'.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-group-format)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-util)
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
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 1 9))
  :group 'nnus-group)

(defcustom nnus-group-show-descriptions t
  "When non-nil, display group descriptions when window width allows."
  :type 'boolean
  :group 'nnus-group)

(defcustom nnus-group-default-sort 'alphabet
  "Default sort key used by `nnus-group-sort-groups'."
  :type '(choice (const :tag "Alphabetical" alphabet)
                 (const :tag "Real name" real-name)
                 (const :tag "Unread count" unread)
                 (const :tag "Level" level)
                 (const :tag "Method" method)
                 (const :tag "Rank" rank)
                 (const :tag "Score" score))
  :set (lambda (sym val)
         (nnus-util-set-choice
          sym val
          '(alphabet real-name unread level method rank score)))
  :group 'nnus-group)

(defcustom nnus-group-confirm-clear-data t
  "When non-nil, prompt interactively before clearing all group marks."
  :type 'boolean
  :group 'nnus-group)

(defcustom nnus-group-layout 'single-line
  "Row layout used in `*nnus-group*' on normal-width windows.
`single-line' displays compact single-line rows (with an aligned
description column at 96 columns or wider).  `two-line' expands a
second detail line with subscription level, watermarks, storage
mode, Agent category, and last sync time.  Narrow sidebars at or
below `nnus-group-sidebar-width-threshold' automatically use a
compact single-line presentation."
  :type '(choice (const :tag "Single-line compact" single-line)
                 (const :tag "Two-line rich detail" two-line))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(single-line two-line)))
  :group 'nnus-group)

(defcustom nnus-group-entry-padding 0.2
  "Vertical separator height between adjacent Group rows on GUI.
Measured in line-height multiples (`0' to `2.0').  Disabled
automatically on text terminals where rows stay strictly integer
lines."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-range sym val 0 2.0))
  :group 'nnus-group)

(defcustom nnus-group-topic-padding 0.35
  "Vertical separator height before top-level Topic headings on GUI.
Measured in line-height multiples (`0' to `2.0'); never inserted
before the first topic or on text terminals."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-range sym val 0 2.0))
  :group 'nnus-group)

(defcustom nnus-group-sidebar-width-threshold 48
  "Maximum window width in columns treated as a narrow sidebar.
When `*nnus-group*' is displayed at or below this column width (for
example alongside `*nnus-summary*'), it switches automatically to
the compact sidebar layout and header-line."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 20 80))
  :group 'nnus-group)

(defvar-local nnus-group--rows nil
  "List of positional group row vectors currently displayed.")

(defvar-local nnus-group--index nil
  "Hash table mapping `gid' to its mutable row vector.")

(defvar-local nnus-group--process-marks nil
  "Session-only hash table of process-marked group IDs.")

(defvar-local nnus-group--status nil
  "Optional transient sync or job status string for the header.")

(defvar-local nnus-group--filter-label "subscribed"
  "Short label describing the active group listing filter.")

(defvar-local nnus-group--last-query nil
  "Plist of arguments used to populate the current group list.")

(defvar-local nnus-group--pending-render nil
  "Pending formatted viewport plist passed from layout to attach.")

(defvar-local nnus-group--row-spans nil
  "List of span vectors relative to `nnus-group--rows-widget' start.")

(defvar-local nnus-group--rows-widget nil
  "Attached `nnus-group-rows' widget for marker-anchored overlays.")

(defvar-local nnus-group--current-overlays nil
  "Reused focus highlight overlays for the active logical row.")

(defvar-local nnus-group--active-gid nil
  "Group ID currently displayed in `*nnus-summary*', or nil.")

(defvar-local nnus-group--last-width nil
  "Last rendered window width for resize reflow detection.")

(defvar-local nnus-group--disconnected nil
  "Non-nil after IPC disconnect until the next successful reload.")

(defvar nnus-group--pending-list-meta nil
  "Parsed metadata from the latest `nnus-group-query-rows' call.")

(defvar-local nnus-group--special-use nil
  "Optional hash table mapping `gid' to RFC 6154 `special_use'.")

(defvar-local nnus-group--health nil
  "Optional hash table mapping `gid' to health metadata plist.")

(defvar-local nnus-group--detail nil
  "Optional hash table mapping `gid' to two-line detail plist.")

(defvar-local nnus-group--view-meta nil
  "Optional plist of view-level daemon metadata for `*nnus-group*'.")

(defvar-local nnus-group-rows-formatter nil
  "Optional formatter `(ROWS CTX)' for `*nnus-group*' rows.
When non-nil, `nnus-group--rows-layout' delegates rendering to this
function (used by `nnus-topic-mode').  Returns a viewport plist
`(:text :spans :banner-lines)' produced by `nnus-group-format-viewport'.")

(defvar-local nnus-group-topic-show-empty-handler nil
  "Optional zero-arg predicate reporting topic empty-visibility state.
Bound buffer-locally by `nnus-topic-mode' so `*nnus-group*' header-line
rendering inspects topic state without importing `nnus-topic'.")

(defvar-local nnus-group-topic-subtree-handler nil
  "Optional zero-arg callback returning group IDs for topic at point.
Bound buffer-locally by `nnus-topic-mode' so callers inspect the
active topic subtree without importing `nnus-topic'.")

(defvar-local nnus-group-after-reload-hook nil
  "Hook run in `*nnus-group*' after `nnus-group-restart' reloads rows.")

(defvar nnus-group--symbolic-arg nil
  "Symbolic prefix argument set by `nnus-symbolic-argument'.")

;;;; Row accessors and state contracts

(defsubst nnus-group-row-gid (row)
  "Return the integer group ID from positional ROW."
  (aref row 0))

(defsubst nnus-group-row-level (row)
  "Return the subscription level (1..9) from positional ROW."
  (aref row 1))

(defsubst nnus-group-row-unread (row)
  "Return the unread article count from positional ROW."
  (aref row 2))

(defsubst nnus-group-row-ticked (row)
  "Return the ticked article count from positional ROW."
  (aref row 3))

(defsubst nnus-group-row-total (row)
  "Return the total article count from positional ROW."
  (aref row 4))

(defsubst nnus-group-row-name (row)
  "Return the newsgroup name string from positional ROW."
  (aref row 5))

(defsubst nnus-group-row-status (row)
  "Return the posting status string from positional ROW, or nil."
  (aref row 6))

(defsubst nnus-group-row-kind (row)
  "Return the integer `group_info.kind' from positional ROW."
  (if (> (length row) 7)
      (or (aref row 7) 0)
    0))

(defsubst nnus-group-row-desc (row)
  "Return the cached description string from positional ROW, or nil."
  (aref row 10))

(defun nnus-group-rows ()
  "Return the list of positional group row vectors in `*nnus-group*'."
  nnus-group--rows)

(defun nnus-group-row-by-gid (gid)
  "Return the displayed group row vector for GID, or nil."
  (and nnus-group--index (gethash gid nnus-group--index)))

(defun nnus-group-row-index (gid)
  "Return the zero-based index of GID in `nnus-group--rows', or nil."
  (cl-position gid nnus-group--rows
               :key #'nnus-group-row-gid
               :test #'eql))

(defun nnus-group-gid-at-point ()
  "Return the group ID at point, or nil if not on a group row."
  (or (get-text-property (point) 'nnus-gid)
      (get-text-property (line-beginning-position) 'nnus-gid)))

(defun nnus-group-row-at-point ()
  "Return the group row vector at point, or nil."
  (when-let* ((gid (nnus-group-gid-at-point)))
    (and nnus-group--index (gethash gid nnus-group--index))))

(defun nnus-group-process-marks ()
  "Return the session process mark hash table for `*nnus-group*'."
  nnus-group--process-marks)

(defun nnus-group-row-health (gid)
  "Return cached health metadata plist for group GID, or nil."
  (and (hash-table-p nnus-group--health)
       (gethash gid nnus-group--health)))

(defun nnus-group-set-status (status &optional expected)
  "Set `*nnus-group*' header banner to STATUS and request refresh.
When EXPECTED is non-nil, replace `nnus-group--status' only if it
currently equals EXPECTED."
  (when (or (null expected) (equal nnus-group--status expected))
    (setq nnus-group--status status)
    (nnus-window-request-refresh (current-buffer) 0.01)))

(defun nnus-group-set-active-gid (gid)
  "Record GID as the active Summary group indicator in `*nnus-group*'."
  (setq nnus-group--active-gid gid))

(defun nnus-group-index-rows (rows)
  "Build a `gid' hash table index over ROWS."
  (let ((tbl (make-hash-table :test 'eql :size (max 16 (length rows)))))
    (dolist (row rows)
      (puthash (nnus-group-row-gid row) row tbl))
    tbl))

(defun nnus-group-ensure-process-marks ()
  "Ensure `nnus-group--process-marks' is initialized as a hash table."
  (unless (hash-table-p nnus-group--process-marks)
    (setq nnus-group--process-marks (make-hash-table :test 'eql)))
  nnus-group--process-marks)

(defun nnus-group-clear-process-marks (&optional gids)
  "Clear GIDS from session process marks, or clear all when GIDS nil."
  (when (hash-table-p nnus-group--process-marks)
    (if gids
        (dolist (gid gids)
          (remhash gid nnus-group--process-marks))
      (clrhash nnus-group--process-marks))))

(defun nnus-group-marked-gids ()
  "Return process-marked group IDs in displayed buffer order, or nil."
  (and (hash-table-p nnus-group--process-marks)
       (> (hash-table-count nnus-group--process-marks) 0)
       (cl-loop for row in nnus-group--rows
                for gid = (nnus-group-row-gid row)
                when (gethash gid nnus-group--process-marks)
                collect gid)))

(defun nnus-group-rows-in-region (beg end &optional exclude-point)
  "Return displayed group IDs between BEG and END in buffer order.
When EXCLUDE-POINT is non-nil, omit the group on the current line."
  (let ((cur-gid (and exclude-point (nnus-group-gid-at-point)))
        (lo (min beg end))
        (hi (max beg end))
        (gids nil)
        (seen (make-hash-table :test 'eql)))
    (save-excursion
      (goto-char lo)
      (beginning-of-line)
      (while (and (< (point) hi) (not (eobp)))
        (when-let* ((gid (nnus-group-gid-at-point)))
          (unless (or (eql gid cur-gid) (gethash gid seen))
            (puthash gid t seen)
            (push gid gids)))
        (forward-line 1)))
    (nreverse gids)))

(defun nnus-group-work-groups (&optional arg)
  "Resolve target group IDs by process/prefix convention with ARG.
Numeric prefix ARG selects ARG groups from point; otherwise active
session process marks are used in buffer order; otherwise the group
at point."
  (let ((len (length nnus-group--rows)))
    (cond
     ((and arg (not (eq arg '-)) (integerp (prefix-numeric-value arg))
           (not (null arg)))
      (let* ((n (prefix-numeric-value arg))
             (idx (nnus-group-row-index (nnus-group-gid-at-point))))
        (unless idx
          (user-error "No group on current line"))
        (if (>= n 0)
            (mapcar #'nnus-group-row-gid
                    (cl-subseq nnus-group--rows
                               idx (min len (+ idx (max 1 n)))))
          (let ((start (max 0 (+ idx n 1))))
            (mapcar #'nnus-group-row-gid
                    (cl-subseq nnus-group--rows start (1+ idx)))))))
     ((and (hash-table-p nnus-group--process-marks)
           (> (hash-table-count nnus-group--process-marks) 0))
      (cl-loop for row in nnus-group--rows
               for gid = (nnus-group-row-gid row)
               when (gethash gid nnus-group--process-marks)
               collect gid))
     (t
      (let ((gid (nnus-group-gid-at-point)))
        (unless gid
          (user-error "No group on current line"))
        (list gid))))))

(defun nnus-group-visible-rows ()
  "Return displayed group row vectors visible in the current buffer."
  (if (not nnus-group-rows-formatter)
      nnus-group--rows
    (let ((out nil))
      (save-excursion
        (goto-char (point-min))
        (while (not (eobp))
          (when-let* ((gid (nnus-group-gid-at-point))
                      (row (and nnus-group--index
                                (gethash gid nnus-group--index))))
            (push row out))
          (forward-line 1)))
      (nreverse out))))

;;;; Focus overlays, TextUI widget, and header-line

(defun nnus-group--rows-origin ()
  "Return start buffer position of `nnus-group-rows' widget, or nil."
  (let* ((w nnus-group--rows-widget)
         (m (and w (widget-get w :from))))
    (and (markerp m)
         (eq (marker-buffer m) (current-buffer))
         (marker-position m))))

(defun nnus-group--span-at-point ()
  "Return span vector enclosing point in `*nnus-group*', or nil."
  (when-let* ((rbeg (nnus-group--rows-origin))
              (spans nnus-group--row-spans))
    (let ((rel (- (point) rbeg)))
      (cl-find-if
       (lambda (sp)
         (and (memq (aref sp 0) '(group topic))
              (<= (aref sp 3) rel)
              (< rel (aref sp 4))))
       spans))))

(defun nnus-group--sync-current-overlay ()
  "Move reused focus overlays to interactive lines of the row at point.
Covers `[bol+1 .. eol-1]' so left and right `1ch' safe-gaps and
standalone vertical separator lines stay unshaded."
  (let* ((rbeg (nnus-group--rows-origin))
         (span (and rbeg (nnus-group--span-at-point)))
         (lines (and span (aref span 6)))
         (ovs nnus-group--current-overlays)
         (used nil))
    (dolist (ln lines)
      (let* ((lbeg (+ rbeg (car ln)))
             (lend (+ rbeg (cdr ln)))
             (obeg (min (point-max) (1+ lbeg)))
             (oend (max obeg (min (point-max) (1- lend))))
             (ov (or (pop ovs)
                     (let ((o (make-overlay obeg oend nil t nil)))
                       (overlay-put o 'face 'nnus-group-current)
                       (overlay-put o 'priority 10)
                       o))))
        (if (< obeg oend)
            (progn
              (move-overlay ov obeg oend (current-buffer))
              (overlay-put ov 'face 'nnus-group-current)
              (push ov used))
          (delete-overlay ov)
          (push ov used))))
    (dolist (extra ovs)
      (delete-overlay extra)
      (push extra used))
    (setq nnus-group--current-overlays (nreverse used))))

(defun nnus-group--active-banners (ascii-p)
  "Return list of `(KIND . TEXT)' top banners for `*nnus-group*'.
ASCII-P chooses ASCII punctuation."
  (let ((out nil)
        (wf (or (plist-get nnus-group--view-meta :writeback-failed) 0)))
    (when nnus-group--disconnected
      (push (cons 'error
                  (if ascii-p
                      "IPC disconnected -- press R to reconnect."
                    "IPC disconnected — press R to reconnect."))
            out))
    (when (> wf 0)
      (push
       (cons 'error
             (format
              "%d write-back operation%s failed; inspect with nnusctl oplog list."
              wf (if (= wf 1) "" "s")))
       out))
    (unless nnus-plugged
      (push (cons 'warning
                  (if ascii-p
                      "Offline mode -- network sync paused.  Press J j to go online."
                    "Offline mode — network sync paused.  Press J j to go online."))
            out))
    (when (and (stringp nnus-group--status)
               (string-prefix-p "failed:" nnus-group--status))
      (push (cons 'error nnus-group--status) out))
    (nreverse out)))

(defun nnus-group--build-format-ctx (width)
  "Build pure `nnus-group-format-viewport' context plist for WIDTH."
  (let* ((win (get-buffer-window (current-buffer) t))
         (frame (and (window-live-p win) (window-frame win)))
         (graphic-p (display-graphic-p frame))
         (gstyle (nnus-render-effective-glyph-style frame))
         (ascii-p (eq gstyle 'ascii)))
    (list :rows nnus-group--rows
          :width width
          :layout nnus-group-layout
          :sidebar-threshold nnus-group-sidebar-width-threshold
          :show-desc nnus-group-show-descriptions
          :entry-padding nnus-group-entry-padding
          :topic-padding nnus-group-topic-padding
          :graphic-p graphic-p
          :gstyle gstyle
          :process-marks nnus-group--process-marks
          :active-gid nnus-group--active-gid
          :special-use nnus-group--special-use
          :health nnus-group--health
          :detail nnus-group--detail
          :banners (nnus-group--active-banners ascii-p)
          :empty-notice
          (cons "No groups shown."
                (if ascii-p
                    "[L] list all | [g] sync"
                  "[L] list all · [g] sync")))))

(defun nnus-group--rows-attach (widget from to)
  "Attach `nnus-group-rows' WIDGET to FROM..TO and install properties."
  (nnus-window-block-attach widget from to)
  (setq nnus-group--rows-widget widget)
  (when nnus-group--pending-render
    (let ((inhibit-read-only t)
          (inhibit-modification-hooks t)
          (buffer-undo-list t)
          (ptext (plist-get nnus-group--pending-render :text)))
      (save-excursion
        (delete-region from to)
        (goto-char from)
        (insert ptext)
        (when widget
          (set-marker (widget-get widget :from) from)
          (set-marker (widget-get widget :to) (point))))
      (setq nnus-group--row-spans
            (plist-get nnus-group--pending-render :spans)
            nnus-group--pending-render nil))
    (nnus-group--sync-current-overlay)))

(defun nnus-group--rows-layout (widget width)
  "Format all group rows for WIDGET at column WIDTH."
  (let* ((rows (widget-get widget :rows))
         (formatter (widget-get widget :formatter))
         (w (max 12 (or width 80)))
         (ctx (nnus-group--build-format-ctx w))
         (rendered
          (if (functionp formatter)
              (funcall formatter rows ctx)
            (nnus-group-format-viewport
             (append (list :entries
                           (nnus-group-format-flat-entries rows))
                     ctx)))))
    (setq nnus-group--last-width w
          nnus-group--pending-render rendered)
    (plist-get rendered :text)))

(define-widget 'nnus-group-rows 'default
  "Top-level block widget rendering `*nnus-group*' rows."
  :textui-layout #'nnus-group--rows-layout
  :textui-attach #'nnus-group--rows-attach)

(defun nnus-group--header-text ()
  "Build the single-line classic header string for `*nnus-group*'."
  (let* ((count (length nnus-group--rows))
         (unread (cl-loop for row in nnus-group--rows
                          sum (nnus-group-row-unread row)))
         (marked (if nnus-group--process-marks
                     (hash-table-count nnus-group--process-marks)
                   0))
         (title (propertize "Groups" 'face 'nnus-header))
         (meta (propertize
                (format "  [%s: %d, %d unread%s]%s%s"
                        (or nnus-group--filter-label "subscribed")
                        count
                        unread
                        (if (> marked 0)
                            (format ", %d marked" marked)
                          "")
                        (if nnus-plugged "" "  [UNPLUGGED]")
                        (if (and nnus-group--status
                                 (not (string-empty-p
                                       nnus-group--status)))
                            (format "  %s" nnus-group--status)
                          ""))
                'face 'nnus-header-status)))
    (concat title meta)))

(defun nnus-group--render-header-line ()
  "Return the sticky two-zone `header-line-format' string for Groups."
  (let* ((count (length nnus-group--rows))
         (unread 0)
         (ticked 0)
         (errors 0)
         (marked (if nnus-group--process-marks
                     (hash-table-count nnus-group--process-marks)
                   0))
         (topic-p (bound-and-true-p nnus-topic-mode))
         (show-empty
          (if (and topic-p
                   (functionp nnus-group-topic-show-empty-handler))
              (funcall nnus-group-topic-show-empty-handler)
            t))
         (win (get-buffer-window (current-buffer) t))
         (frame (and (window-live-p win) (window-frame win)))
         (gstyle (nnus-render-effective-glyph-style frame)))
    (dolist (row nnus-group--rows)
      (setq unread (+ unread (or (nnus-group-row-unread row) 0))
            ticked (+ ticked (or (nnus-group-row-ticked row) 0)))
      (when (nnus-group-format-row-has-error-p
             row (nnus-group-row-health (nnus-group-row-gid row)))
        (setq errors (1+ errors))))
    (nnus-render-header-line-zones
     (nnus-group-format-header-spec
      (list :connected (not nnus-group--disconnected)
            :plugged nnus-plugged
            :status nnus-group--status
            :last-sync (plist-get nnus-group--view-meta :last-sync)
            :topic-mode topic-p
            :show-empty show-empty
            :filter-label nnus-group--filter-label
            :layout nnus-group-layout
            :unread unread
            :shown count
            :ticked ticked
            :marked marked
            :errors errors
            :writeback-failed
            (plist-get nnus-group--view-meta :writeback-failed)
            :writeback-pending
            (plist-get nnus-group--view-meta :writeback-pending)
            :config-warnings
            (plist-get nnus-group--view-meta :config-warnings)
            :symbolic-arg nnus-group--symbolic-arg
            :sidebar-threshold nnus-group-sidebar-width-threshold
            :gstyle gstyle))
     (window-body-width))))

(defun nnus-group--sync-header-line ()
  "Sync buffer-local `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-group--render-header-line)))))

(defun nnus-group-render (_width)
  "Render `*nnus-group*' as a TextUI top-level frame list."
  (nnus-group--sync-header-line)
  (let ((rows-block
         (list :type 'nnus-group-rows
               :rows nnus-group--rows
               :show-desc nnus-group-show-descriptions
               :process-marks nnus-group--process-marks
               :formatter nnus-group-rows-formatter)))
    (if nnus-ui-use-header-line
        (list rows-block)
      (list
       (list :type :text
             :value (nnus-group--header-text)
             :wrap 'greedy
             :align 'left)
       (list :type 'nnus-window-newline)
       rows-block))))

;;;; Anchor and movement primitives

(defun nnus-group-goto-gid (gid)
  "Move point to the interactive start of group GID.
Returns non-nil when found."
  (when gid
    (let* ((rbeg (nnus-group--rows-origin))
           (sp (and rbeg
                    (cl-find-if
                     (lambda (s)
                       (and (eq (aref s 0) 'group)
                            (eql (aref s 1) gid)))
                     nnus-group--row-spans)))
           (pos (if sp
                    (min (point-max) (+ rbeg (aref sp 5)))
                  (text-property-any (point-min) (point-max)
                                     'nnus-gid gid))))
      (when pos
        (goto-char pos)
        (nnus-group--sync-current-overlay)
        t))))

(defun nnus-group-goto-first-row ()
  "Move point to the first group row if any exists."
  (let* ((rbeg (nnus-group--rows-origin))
         (sp (and rbeg
                  (cl-find-if (lambda (s) (eq (aref s 0) 'group))
                              nnus-group--row-spans))))
    (cond
     (sp
      (goto-char (min (point-max) (+ rbeg (aref sp 5))))
      (nnus-group--sync-current-overlay))
     ((get-text-property (point-min) 'nnus-gid)
      (goto-char (point-min))
      (nnus-group--sync-current-overlay))
     (t
      (let ((pos (next-single-property-change (point-min) 'nnus-gid)))
        (when (and pos (get-text-property pos 'nnus-gid))
          (goto-char pos)
          (nnus-group--sync-current-overlay)))))))

(defun nnus-group-goto-tid (tid)
  "Move point to the topic header line carrying `nnus-tid' TID.
Returns non-nil when found."
  (when tid
    (let* ((rbeg (nnus-group--rows-origin))
           (sp (and rbeg
                    (cl-find-if
                     (lambda (s)
                       (and (eq (aref s 0) 'topic)
                            (eql (aref s 1) tid)))
                     nnus-group--row-spans)))
           (pos (if sp
                    (min (point-max) (+ rbeg (aref sp 5)))
                  (text-property-any (point-min) (point-max)
                                     'nnus-tid tid))))
      (when pos
        (goto-char pos)
        (nnus-group--sync-current-overlay)
        t))))

(defun nnus-group--capture-anchor ()
  "Capture the semantic row anchor at point in `*nnus-group*'."
  (let ((bol (line-beginning-position)))
    (cond
     ((get-text-property bol 'nnus-tid)
      (cons 'tid (get-text-property bol 'nnus-tid)))
     ((nnus-group-gid-at-point)
      (cons 'gid (nnus-group-gid-at-point)))
     (t nil))))

(defun nnus-group--restore-anchor (anchor)
  "Restore point in `*nnus-group*' to semantic row ANCHOR."
  (pcase anchor
    (`(tid . ,tid) (nnus-group-goto-tid tid))
    (`(gid . ,gid) (nnus-group-goto-gid gid))
    (_ nil)))

(defun nnus-group--move-matching-buffer (n pred)
  "Move by N visible logical groups matching PRED, skipping topic rows."
  (let ((dir (if (< n 0) -1 1))
        (steps (abs n))
        (last-gid (nnus-group-gid-at-point))
        (found-gid nil)
        (found-pos nil))
    (save-excursion
      (beginning-of-line)
      (while (and (> steps 0) (= (forward-line dir) 0))
        (let ((gid (nnus-group-gid-at-point)))
          (when (and gid (not (eql gid last-gid)))
            (setq last-gid gid)
            (when-let* ((row (and nnus-group--index
                                  (gethash gid nnus-group--index))))
              (when (funcall pred row)
                (setq found-gid gid
                      found-pos (line-beginning-position)
                      steps (1- steps))))))))
    (if found-pos
        (progn
          (goto-char found-pos)
          (when-let* ((rbeg (nnus-group--rows-origin))
                      (sp (nnus-group--span-at-point)))
            (goto-char (min (point-max) (+ rbeg (aref sp 5)))))
          (ignore found-gid)
          (nnus-group--sync-current-overlay)
          t)
      (message "No more matching groups")
      nil)))

(defun nnus-group-move-matching (n pred)
  "Move cursor by N rows satisfying PRED without entering any group.
Returns non-nil when point moved."
  (if nnus-group-rows-formatter
      (nnus-group--move-matching-buffer n pred)
    (let* ((rows nnus-group--rows)
           (len (length rows)))
      (when (> len 0)
        (let* ((dir (if (< n 0) -1 1))
               (steps (abs n))
               (cur (nnus-group-row-index (nnus-group-gid-at-point)))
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
              (nnus-group-goto-gid
               (nnus-group-row-gid (nth found rows)))
            (message "No more matching groups")
            nil))))))

;;;; Querying, metadata projection, and row updates

(defun nnus-group--list-params (params)
  "Augment `group.list' PARAMS with `:with_detail' for `two-line'."
  (let ((copy (copy-sequence params)))
    (if (eq nnus-group-layout 'two-line)
        (plist-put copy :with_detail t)
      copy)))

(defun nnus-group--merge-table (dst src)
  "Merge entries from hash table SRC into DST, returning DST or SRC."
  (cond
   ((null src) dst)
   ((null dst) src)
   (t
    (maphash (lambda (k v) (puthash k v dst)) src)
    dst)))

(defun nnus-group--parse-list-response (res &optional name-rx desc-rx)
  "Parse `group.list' response RES with optional NAME-RX and DESC-RX.
Returns `(ROWS . META)' where META holds optional sparse tables and
view-level scalars."
  (let* ((raw (plist-get res :rows))
         (all (if (vectorp raw) (append raw nil) raw))
         (su-vec (plist-get res :special_use))
         (hl-vec (plist-get res :health))
         (dt-vec (plist-get res :detail))
         (su-tbl (and (vectorp su-vec) (make-hash-table :test 'eql)))
         (hl-tbl (and (vectorp hl-vec) (make-hash-table :test 'eql)))
         (dt-tbl (and (vectorp dt-vec) (make-hash-table :test 'eql)))
         (idx 0)
         (kept nil))
    (dolist (row all)
      (let ((gid (nnus-group-row-gid row))
            (name (nnus-group-row-name row))
            (desc (or (nnus-group-row-desc row) "")))
        (when (and su-tbl (< idx (length su-vec)))
          (let ((v (aref su-vec idx)))
            (when (and (stringp v) (not (string-empty-p v)))
              (puthash gid v su-tbl))))
        (when (and hl-tbl (< idx (length hl-vec)))
          (let ((v (aref hl-vec idx)))
            (when (and v (listp v))
              (puthash gid v hl-tbl))))
        (when (and dt-tbl (< idx (length dt-vec)))
          (let ((v (aref dt-vec idx)))
            (when (and v (listp v))
              (puthash gid v dt-tbl))))
        (when (and (or (null name-rx)
                       (string-match-p name-rx name))
                   (or (null desc-rx)
                       (string-match-p desc-rx name)
                       (string-match-p desc-rx desc)))
          (push row kept)))
      (setq idx (1+ idx)))
    (cons
     (nreverse kept)
     (list :special-use
           (and su-tbl (> (hash-table-count su-tbl) 0) su-tbl)
           :health
           (and hl-tbl (> (hash-table-count hl-tbl) 0) hl-tbl)
           :detail
           (and dt-tbl (> (hash-table-count dt-tbl) 0) dt-tbl)
           :view-meta
           (list :last-sync (plist-get res :last_sync)
                 :writeback-pending
                 (or (plist-get res :writeback_pending) 0)
                 :writeback-failed
                 (or (plist-get res :writeback_failed) 0)
                 :config-warnings
                 (or (plist-get res :config_warnings) 0))
           :plugged-present (and (plist-member res :plugged) t)
           :plugged (eq (plist-get res :plugged) t)))))

(defun nnus-group--apply-list-meta (meta &optional merge)
  "Install parsed `group.list' META into buffer-local projection state.
When MERGE is non-nil, preserve existing hash entries for other rows."
  (when meta
    (if merge
        (setq nnus-group--special-use
              (nnus-group--merge-table
               nnus-group--special-use (plist-get meta :special-use))
              nnus-group--health
              (nnus-group--merge-table
               nnus-group--health (plist-get meta :health))
              nnus-group--detail
              (nnus-group--merge-table
               nnus-group--detail (plist-get meta :detail)))
      (setq nnus-group--special-use (plist-get meta :special-use)
            nnus-group--health (plist-get meta :health)
            nnus-group--detail (plist-get meta :detail)))
    (setq nnus-group--view-meta (plist-get meta :view-meta))
    (when (plist-get meta :plugged-present)
      (setq nnus-plugged (plist-get meta :plugged)))))

(defun nnus-group-consume-list-meta (&optional merge)
  "Apply and clear pending `group.list' metadata.
When MERGE is non-nil, merge sparse tables with existing entries."
  (when nnus-group--pending-list-meta
    (let ((meta nnus-group--pending-list-meta))
      (setq nnus-group--pending-list-meta nil)
      (nnus-group--apply-list-meta meta merge))))

(defun nnus-group-set-rows (rows &optional label query keep-gid)
  "Replace displayed ROWS in `*nnus-group*' and refresh synchronously.
LABEL updates the header filter label, QUERY records the reload
spec, and KEEP-GID restores point to that group when present."
  (let ((target-gid (or keep-gid (nnus-group-gid-at-point)))
        (target-tid (and (null keep-gid)
                         (get-text-property
                          (line-beginning-position) 'nnus-tid))))
    (nnus-group-consume-list-meta)
    (setq nnus-group--rows rows
          nnus-group--disconnected nil
          nnus-group--index (nnus-group-index-rows rows))
    (when label
      (setq nnus-group--filter-label label))
    (when query
      (setq nnus-group--last-query query))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (cond
     ((and target-tid (nnus-group-goto-tid target-tid)) t)
     ((nnus-group-goto-gid target-gid) t)
     (t (nnus-group-goto-first-row)))))

(defun nnus-group-query-rows (params &optional name-rx desc-rx)
  "Call `group.list' with PARAMS and optional NAME-RX / DESC-RX.
Returns a list of mutable positional group row vectors and caches
any sparse projection metadata for the next `nnus-group-set-rows'."
  (let* ((res (car (nnus-ipc-call
                    "group.list" (nnus-group--list-params params))))
         (parsed (nnus-group--parse-list-response
                  res name-rx desc-rx)))
    (setq nnus-group--pending-list-meta (cdr parsed))
    (car parsed)))

(defun nnus-group-reload (&optional keep-gid)
  "Reload `*nnus-group*' rows from `nnusd' using the active query.
Optional KEEP-GID moves point to that group after refreshing."
  (let* ((query (or nnus-group--last-query
                    (list :params (list :min_level 1
                                        :max_level
                                        nnus-group-default-level
                                        :with_desc t))))
         (rows (nnus-group-query-rows
                (plist-get query :params)
                (plist-get query :name-rx)
                (plist-get query :desc-rx))))
    (nnus-group-set-rows rows nil query keep-gid)
    rows))

(defun nnus-group-reload-async (buf &optional keep-gid)
  "Reload the active group listing in BUF asynchronously via IPC.
When KEEP-GID is non-nil, move point to KEEP-GID after refresh."
  (when (and (buffer-live-p buf) (nnus-ipc-connected-p))
    (with-current-buffer buf
      (let* ((query nnus-group--last-query)
             (params (or (plist-get query :params)
                         (list :min_level 1
                               :max_level nnus-group-default-level
                               :with_desc t)))
             (name-rx (plist-get query :name-rx))
             (desc-rx (plist-get query :desc-rx)))
        (nnus-ipc-call-async
         "group.list"
         (nnus-group--list-params params)
         (lambda (res _blob)
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (let ((parsed (nnus-group--parse-list-response
                              res name-rx desc-rx)))
                 (setq nnus-group--pending-list-meta nil)
                 (nnus-group--apply-list-meta (cdr parsed))
                 (nnus-group-set-rows
                  (car parsed) nil nil keep-gid))))))))))

(defun nnus-group-restart ()
  "Reconnect to `nnusd' and reload the current group listing."
  (interactive)
  (nnus-ipc-reconnect)
  (let ((rows (nnus-group-reload)))
    (run-hooks 'nnus-group-after-reload-hook)
    (message "Reconnected to nnusd and reloaded %d groups"
             (length rows))))

;;;###autoload
(defun nnus-group-toggle-layout ()
  "Toggle `*nnus-group*' between `single-line' and `two-line' layout.
In narrow sidebars at or below `nnus-group-sidebar-width-threshold',
the option updates immediately and takes full effect when widened."
  (interactive)
  (setq nnus-group-layout
        (if (eq nnus-group-layout 'two-line)
            'single-line
          'two-line))
  (if (and (derived-mode-p 'nnus-group-mode)
           (eq nnus-group-layout 'two-line)
           (nnus-ipc-connected-p)
           nnus-group--last-query)
      (nnus-group-reload-async (current-buffer)
                               (nnus-group-gid-at-point))
    (when (derived-mode-p 'textui-mode)
      (nnus-window-refresh-preserving-anchor (current-buffer))))
  (message "Group layout: %s" nnus-group-layout))

(defun nnus-symbolic-argument (char)
  "Read symbolic prefix CHAR and execute the following key command."
  (interactive "cSymbolic argument: ")
  (let* ((nnus-group--symbolic-arg char)
         (keys (read-key-sequence-vector
                (format "Symbolic (%c)- " char)))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (call-interactively cmd)))

(defun nnus-group-apply-description-rows (rows)
  "Apply cached description ROWS into `nnus-group--index'.
Returns the count of updated groups."
  (let ((updated 0))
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
    updated))

(defun nnus-group-apply-level-updates (pairs)
  "Apply `(GID LEVEL)' PAIRS returned by `group.level' to buffer."
  (when (vectorp pairs)
    (dotimes (i (length pairs))
      (let* ((item (aref pairs i))
             (gid (aref item 0))
             (lv (aref item 1))
             (row (and nnus-group--index
                       (gethash gid nnus-group--index))))
        (when row
          (aset row 1 lv)))))
  (when (derived-mode-p 'textui-mode)
    (textui-refresh (current-buffer))))

(defun nnus-group-remove-killed-rows (killed-vec)
  "Remove KILLED-VEC group IDs from `*nnus-group*' and refresh."
  (let ((killed (make-hash-table :test 'eql))
        (cur-idx (or (nnus-group-row-index
                      (nnus-group-gid-at-point))
                     0)))
    (when (vectorp killed-vec)
      (dotimes (i (length killed-vec))
        (let ((gid (aref killed-vec i)))
          (puthash gid t killed)
          (when (hash-table-p nnus-group--process-marks)
            (remhash gid nnus-group--process-marks)))))
    (let* ((kept (seq-remove
                  (lambda (r)
                    (gethash (nnus-group-row-gid r) killed))
                  nnus-group--rows))
           (next-gid (and kept
                          (nnus-group-row-gid
                           (nth (min cur-idx (1- (length kept)))
                                kept)))))
      (nnus-group-set-rows kept nil nil next-gid))))

(defun nnus-group-apply-order (order-vec &optional keep-gid)
  "Reorder displayed groups according to `(GID POS)' ORDER-VEC.
Optional KEEP-GID preserves cursor position on that group."
  (when (vectorp order-vec)
    (let ((pos-map (make-hash-table :test 'eql :size (length order-vec))))
      (dotimes (i (length order-vec))
        (let ((pair (aref order-vec i)))
          (puthash (aref pair 0) (aref pair 1) pos-map)))
      (dolist (row nnus-group--rows)
        (when-let* ((p (gethash (nnus-group-row-gid row) pos-map)))
          (aset row 9 p)))
      (let ((sorted (sort (copy-sequence nnus-group--rows)
                          (lambda (a b)
                            (< (aref a 9) (aref b 9))))))
        (nnus-group-set-rows sorted nil nil keep-gid)))))

(defun nnus-group-run-catchup (gids all clear)
  "Invoke `group.catchup' for GIDS with flags ALL and CLEAR."
  (let* ((res (car (nnus-ipc-call
                    "group.catchup"
                    (list :targets (vconcat gids)
                          :all (if all t :false)
                          :clear (if clear t :false)))))
         (pairs (plist-get res :rows)))
    (nnus-group-clear-process-marks gids)
    (when (vectorp pairs)
      (dotimes (i (length pairs))
        (let* ((item (aref pairs i))
               (gid (aref item 0))
               (unread (aref item 1))
               (row (and nnus-group--index
                         (gethash gid nnus-group--index))))
          (when row
            (aset row 2 unread)
            (when (or all clear)
              (aset row 3 0))))))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (length gids)))

;;;; Daemon event handling and mode hook setup

(defun nnus-group--on-summary-active-group (gid)
  "Update active Summary gutter indicator to GID across group buffers."
  (when-let* ((buf (get-buffer nnus-group-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (unless (eql nnus-group--active-gid gid)
          (setq nnus-group--active-gid gid)
          (nnus-window-request-refresh buf 0.01))))))

(defun nnus-group--on-disconnect ()
  "Mark `*nnus-group*' disconnected and refresh diagnostic banner."
  (when-let* ((buf (get-buffer nnus-group-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (setq nnus-group--disconnected t)
        (nnus-window-request-refresh buf 0.01)))))

(defun nnus-group--on-resize (&optional _frame)
  "Schedule reflow when `*nnus-group*' window width changes."
  (when-let* ((win (get-buffer-window (current-buffer) t)))
    (let ((w (max 12 (1- (window-body-width win)))))
      (unless (eql w nnus-group--last-width)
        (nnus-window-request-refresh (current-buffer) 0.02)))))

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
          ("group.descriptions"
           (let ((rows (plist-get payload :rows)))
             (when (> (nnus-group-apply-description-rows rows) 0)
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
          ("server.state"
           (run-at-time 0 nil #'nnus-group-reload-async buf))
          ("job.state"
           (let ((state (plist-get payload :state))
                 (kind (plist-get payload :kind))
                 (err (plist-get payload :error)))
             (cond
              ((equal state "done")
               (setq nnus-group--status nil)
               (nnus-window-request-refresh buf)
               (run-hook-with-args 'nnus-after-sync-functions
                                   (plist-get payload :server)
                                   payload)
               (when (member kind '("feed-poll" "expunge"))
                 (run-at-time
                  0 nil #'nnus-group-reload-async buf)))
              ((equal state "failed")
               (setq nnus-group--status
                     (format "failed: %s" (or err "error")))
               (nnus-window-request-refresh buf)
               (when (member kind '("feed-poll" "expunge"))
                 (run-at-time
                  0 nil #'nnus-group-reload-async buf)))))))))))

(defun nnus-group--on-kill ()
  "Detach global event hooks when the last group buffer is killed."
  (dolist (ov nnus-group--current-overlays)
    (when (overlayp ov) (delete-overlay ov)))
  (setq nnus-group--current-overlays nil)
  (let ((others
         (seq-filter
          (lambda (b)
            (and (not (eq b (current-buffer)))
                 (with-current-buffer b
                   (derived-mode-p 'nnus-group-mode))))
          (buffer-list))))
    (unless others
      (remove-hook 'nnus-ipc-event-functions
                   #'nnus-group--handle-event)
      (remove-hook 'nnus-ipc-disconnect-hook
                   #'nnus-group--on-disconnect)
      (remove-hook 'nnus-summary-active-group-functions
                   #'nnus-group--on-summary-active-group))))

(defun nnus-group-core-setup-mode ()
  "Initialize buffer-local state and hooks for `nnus-group-mode'."
  (setq-local truncate-lines t)
  (setq-local cursor-type 'bar)
  (when (bound-and-true-p hl-line-mode)
    (hl-line-mode -1))
  (nnus-render-activate-theme-sync)
  (nnus-group--sync-header-line)
  (setq-local nnus-window-capture-anchor-function
              #'nnus-group--capture-anchor)
  (setq-local nnus-window-restore-anchor-function
              #'nnus-group--restore-anchor)
  (add-hook 'post-command-hook
            #'nnus-group--sync-current-overlay nil t)
  (add-hook 'window-size-change-functions
            #'nnus-group--on-resize nil t)
  (add-hook 'nnus-ipc-event-functions #'nnus-group--handle-event)
  (add-hook 'nnus-ipc-disconnect-hook #'nnus-group--on-disconnect)
  (add-hook 'nnus-summary-active-group-functions
            #'nnus-group--on-summary-active-group)
  (add-hook 'kill-buffer-hook #'nnus-group--on-kill nil t))

(provide 'nnus-group-core)
;;; nnus-group-core.el ends here
