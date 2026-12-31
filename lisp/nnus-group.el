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
(require 'nnus-group-format)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(autoload 'nnus-agent-sync-state "nnus-agent"
  "Refresh cached plugged state and covered servers from `nnusd'." nil)
(autoload 'nnus-agent-toggle-plugged "nnus-agent"
  "Toggle whether nnus is plugged or unplugged." t)
(autoload 'nnus-agent-toggle-group-plugged "nnus-agent"
  "Toggle offline status of the server owning the group at point." t)
(autoload 'nnus-enter-category-buffer "nnus-agent"
  "Open the `*nnus-category*' declarative Agent policy buffer." t)
(autoload 'nnus-agent-add-group "nnus-agent"
  "Assign target groups to an Agent category." t)
(autoload 'nnus-agent-remove-group "nnus-agent"
  "Return target groups to the default Agent category." t)
(autoload 'nnus-agent-fetch-session "nnus-agent"
  "Fetch policy-eligible bodies across all groups." t)
(autoload 'nnus-agent-fetch-groups "nnus-agent"
  "Fetch policy-eligible bodies for target groups." t)
(autoload 'nnus-agent-synchronize-flags "nnus-agent"
  "Synchronize pending offline flags with remote servers." t)
(autoload 'nnus-group-read-ephemeral-search-group "nnus-search"
  "Open an ephemeral search Summary buffer." t)
(autoload 'nnus-group-make-search-group "nnus-search"
  "Create a persistent search group." t)
(autoload 'nnus-topic-mode "nnus-topic"
  "Minor mode for organizing `*nnus-group*' into foldable topics." t)
(autoload 'nnus-group-enter-server-mode "nnus-server"
  "Open the `*nnus-server*' buffer." t)
(autoload 'nnus-group-browse-foreign-server "nnus-server"
  "Browse a foreign read-only NNTP server." t)
(autoload 'nnus-group-list-active "nnus-server"
  "List active groups from a server in `*nnus-browse*'." t)
(autoload 'nnus-group-find-new-groups "nnus-server"
  "Scan servers for newly available groups." t)
(autoload 'nnus-group-check-bogus-groups "nnus-server"
  "Check subscribed groups for bogus or removed entries." t)
(autoload 'nnus-summary-open "nnus-summary"
  "Open `*nnus-summary*' for a newsgroup." nil)
(autoload 'nnus-summary-open-search "nnus-summary"
  "Open `*nnus-summary*' for an ephemeral search query." nil)
(autoload 'nnus-summary-resolve-selection "nnus-summary"
  "Resolve Gnus-compatible article count selection for group entry."
  nil)
(declare-function nnus-summary-current-gid "nnus-summary"
                  (&optional buffer))
(declare-function nnus-topic-tid-at-point "nnus-topic" ())
(declare-function nnus-topic-show-empty-p "nnus-topic" ())
(declare-function nnus-topic-subtree-gids "nnus-topic"
                  (tid &optional displayed-only))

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

(defun nnus-group-rows ()
  "Return the list of positional group row vectors in `*nnus-group*'."
  nnus-group--rows)

(defun nnus-group-row-by-gid (gid)
  "Return the displayed group row vector for GID, or nil."
  (and nnus-group--index (gethash gid nnus-group--index)))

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

(defvar-local nnus-group-after-reload-hook nil
  "Hook run in `*nnus-group*' after `nnus-group-restart' reloads rows.")

(defvar nnus-group--symbolic-arg nil
  "Symbolic prefix argument set by `nnus-symbolic-argument'.")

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
         (w (max 20 (or width 80)))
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
         (show-empty (if (and topic-p
                              (fboundp 'nnus-topic-show-empty-p))
                         (nnus-topic-show-empty-p)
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

(defun nnus-group--render (_width)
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

(defun nnus-group--rebuild-index (rows)
  "Build a `gid' hash table index over ROWS."
  (let ((tbl (make-hash-table :test 'eql :size (max 16 (length rows)))))
    (dolist (row rows)
      (puthash (nnus-group-row-gid row) row tbl))
    tbl))

(defun nnus-group-gid-at-point ()
  "Return the group ID at point, or nil if not on a group row."
  (or (get-text-property (point) 'nnus-gid)
      (get-text-property (line-beginning-position) 'nnus-gid)))

(defun nnus-group--row-at-point ()
  "Return the group row vector at point, or nil."
  (when-let* ((gid (nnus-group-gid-at-point)))
    (and nnus-group--index (gethash gid nnus-group--index))))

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
    (let ((w (max 20 (1- (window-body-width win)))))
      (unless (eql w nnus-group--last-width)
        (nnus-window-request-refresh (current-buffer) 0.02)))))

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
      (nnus-group--reload-async (current-buffer)
                                (nnus-group-gid-at-point))
    (when (derived-mode-p 'textui-mode)
      (nnus-window-refresh-preserving-anchor (current-buffer))))
  (message "Group layout: %s" nnus-group-layout))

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

(defun nnus-group-set-rows (rows &optional label query keep-gid)
  "Replace displayed ROWS in `*nnus-group*' and refresh synchronously.
LABEL updates the header filter label, QUERY records the reload
spec, and KEEP-GID restores point to that group when present."
  (let ((target-gid (or keep-gid (nnus-group-gid-at-point)))
        (target-tid (and (null keep-gid)
                         (get-text-property
                          (line-beginning-position) 'nnus-tid))))
    (when nnus-group--pending-list-meta
      (nnus-group--apply-list-meta nnus-group--pending-list-meta)
      (setq nnus-group--pending-list-meta nil))
    (setq nnus-group--rows rows
          nnus-group--disconnected nil
          nnus-group--index (nnus-group--rebuild-index rows))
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

(defun nnus-group--combine-rows (op other)
  "Combine `nnus-group--rows' with OTHER using set operator OP.
OP is one of `plus' (union), `flush' (difference), or `limit'
\(intersection)."
  (let ((other-ids (make-hash-table :test 'eql)))
    (dolist (row other)
      (puthash (nnus-group-row-gid row) t other-ids))
    (pcase op
      ('plus
       (let ((have (make-hash-table :test 'eql))
             (added nil))
         (dolist (row nnus-group--rows)
           (puthash (nnus-group-row-gid row) t have))
         (dolist (row other)
           (unless (gethash (nnus-group-row-gid row) have)
             (push row added)))
         (append nnus-group--rows (nreverse added))))
      ('flush
       (seq-remove (lambda (row)
                     (gethash (nnus-group-row-gid row) other-ids))
                   nnus-group--rows))
      ('limit
       (seq-filter (lambda (row)
                     (gethash (nnus-group-row-gid row) other-ids))
                   nnus-group--rows))
      (_ other))))

(defun nnus-group--subkey-query (key &optional arg)
  "Query group rows corresponding to listing subkey KEY with ARG."
  (let ((lvl (if arg
                 (prefix-numeric-value arg)
               nnus-group-default-level)))
    (pcase key
      (?!
       (nnus-group-query-rows
        '(:min_level 1 :max_level 9 :ticked_only t :with_desc t)))
      (??
       (nnus-group-query-rows
        '(:min_level 1 :max_level 9 :dormant_only t :with_desc t)))
      (?c
       (nnus-group-query-rows
        '(:min_level 1 :max_level 9 :persistent_only t :with_desc t)))
      (?l
       (let ((target (if arg
                         (prefix-numeric-value arg)
                       (read-number "List level (1-9): " 3))))
         (nnus-group-query-rows
          (list :min_level target :max_level target :with_desc t))))
      (?M
       (let ((rx (read-regexp "Match all groups (regexp): ")))
         (nnus-group-query-rows
          '(:min_level 1 :max_level 9 :with_desc t) rx)))
      (?m
       (let ((rx (read-regexp "Match unread groups (regexp): ")))
         (nnus-group-query-rows
          '(:min_level 1 :max_level 9 :unread_only t :with_desc t)
          rx)))
      (?A
       (nnus-group-query-rows
        '(:min_level 1 :max_level 8 :with_desc t)))
      (?u
       (nnus-group-query-rows
        (list :min_level 1 :max_level lvl :with_desc t)))
      (?s
       (nnus-group-query-rows
        (list :min_level 1 :max_level lvl
              :unread_only t :with_desc t)))
      (?z
       (nnus-group-query-rows
        '(:min_level 8 :max_level 8 :with_desc t)))
      (?k
       (nnus-group-query-rows
        '(:min_level 9 :max_level 9 :with_desc t)))
      (_ (user-error "Unknown group listing selector: %c" key)))))

(defun nnus-group--apply-set-op (op &optional arg)
  "Apply set combiner OP (`plus', `flush', or `limit') with ARG."
  (let* ((keys (this-command-keys-vector))
         (subkey (aref keys (1- (length keys))))
         (other (nnus-group--subkey-query subkey arg))
         (meta nnus-group--pending-list-meta)
         (next (nnus-group--combine-rows op other)))
    (setq nnus-group--pending-list-meta nil)
    (nnus-group--apply-list-meta meta t)
    (nnus-group-set-rows
     next (format "%s:%c" op subkey))))

;;;; Pure-cursor navigation commands

(defun nnus-group--row-index (gid)
  "Return the zero-based index of GID in `nnus-group--rows', or nil."
  (cl-position gid nnus-group--rows
               :key #'nnus-group-row-gid
               :test #'eql))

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

(defun nnus-group--move-matching (n pred)
  "Move cursor by N rows satisfying PRED without entering any group.
Returns non-nil when point moved."
  (if nnus-group-rows-formatter
      (nnus-group--move-matching-buffer n pred)
    (let* ((rows nnus-group--rows)
           (len (length rows)))
      (when (> len 0)
        (let* ((dir (if (< n 0) -1 1))
               (steps (abs n))
               (cur (nnus-group--row-index (nnus-group-gid-at-point)))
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
   (or n 1) (lambda (r) (> (nnus-group-row-unread r) 0))))

(defun nnus-group-prev-unread-group (&optional n)
  "Move cursor to the Nth previous unread group without entering it."
  (interactive "p")
  (nnus-group--move-matching
   (- (or n 1)) (lambda (r) (> (nnus-group-row-unread r) 0))))

(defun nnus-group-next-unread-group-same-level (&optional n)
  "Move cursor to the Nth next unread group at the current level."
  (interactive "p")
  (let* ((cur (nnus-group--row-at-point))
         (lvl (and cur (nnus-group-row-level cur))))
    (unless lvl
      (user-error "No group on current line"))
    (nnus-group--move-matching
     (or n 1)
     (lambda (r)
       (and (> (nnus-group-row-unread r) 0)
            (= (nnus-group-row-level r) lvl))))))

(defun nnus-group-prev-unread-group-same-level (&optional n)
  "Move cursor to the Nth previous unread group at the current level."
  (interactive "p")
  (let* ((cur (nnus-group--row-at-point))
         (lvl (and cur (nnus-group-row-level cur))))
    (unless lvl
      (user-error "No group on current line"))
    (nnus-group--move-matching
     (- (or n 1))
     (lambda (r)
       (and (> (nnus-group-row-unread r) 0)
            (= (nnus-group-row-level r) lvl))))))

(defun nnus-group--visible-rows ()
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

(defun nnus-group-first-unread-group ()
  "Move cursor to the first displayed group with unread articles."
  (interactive)
  (let ((row (seq-find (lambda (r) (> (nnus-group-row-unread r) 0))
                       (nnus-group--visible-rows))))
    (if row
        (nnus-group-goto-gid (nnus-group-row-gid row))
      (message "No unread groups"))))

(defun nnus-group-best-unread-group ()
  "Move cursor to the highest-priority (lowest-level) unread group."
  (interactive)
  (let ((best nil))
    (dolist (row (nnus-group--visible-rows))
      (when (> (nnus-group-row-unread row) 0)
        (when (or (null best)
                  (< (nnus-group-row-level row)
                     (nnus-group-row-level best)))
          (setq best row))))
    (if best
        (nnus-group-goto-gid (nnus-group-row-gid best))
      (message "No unread groups"))))

(defun nnus-group-jump-to-group (group)
  "Move cursor to newsgroup GROUP, adding it to the list if needed."
  (interactive
   (let* ((all (nnus-group-query-rows
                '(:min_level 1 :max_level 9 :with_desc t)))
          (names (mapcar #'nnus-group-row-name all)))
     (list (completing-read "Jump to group: " names nil t))))
  (let ((found (seq-find (lambda (r)
                           (equal (nnus-group-row-name r) group))
                         nnus-group--rows)))
    (unless found
      (let* ((all (nnus-group-query-rows
                   '(:min_level 1 :max_level 9 :with_desc t)))
             (row (seq-find (lambda (r)
                              (equal (nnus-group-row-name r) group))
                            all)))
        (unless row
          (user-error "No such group: %s" group))
        (setq found row)
        (nnus-group-set-rows
         (append nnus-group--rows (list row))
         nil nil (nnus-group-row-gid row))))
    (nnus-group-goto-gid (nnus-group-row-gid found))))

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
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows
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
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows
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
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows
     rows (format "level %d" level) (list :params params))))

(defun nnus-group-list-matching (regexp)
  "List groups with unread articles whose names match REGEXP."
  (interactive "sList unread groups matching regexp: ")
  (let* ((params '(:min_level 1 :max_level 9
                              :unread_only t :with_desc t))
         (rows (nnus-group-query-rows params regexp)))
    (nnus-group-set-rows
     rows (format "match /%s/" regexp)
     (list :params params :name-rx regexp))))

(defun nnus-group-list-all-matching (regexp)
  "List all groups whose names match REGEXP."
  (interactive "sList all groups matching regexp: ")
  (let* ((params '(:min_level 1 :max_level 9 :with_desc t))
         (rows (nnus-group-query-rows params regexp)))
    (nnus-group-set-rows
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
         (rows (nnus-group-query-rows params nil regexp)))
    (nnus-group-set-rows
     rows (format "desc /%s/" regexp)
     (list :params params :desc-rx regexp))))

(defun nnus-group-list-zombies ()
  "List all zombie newsgroups (level 8)."
  (interactive)
  (let* ((params '(:min_level 8 :max_level 8 :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "zombies" (list :params params))))

(defun nnus-group-list-killed ()
  "List all killed newsgroups (level 9)."
  (interactive)
  (let* ((params '(:min_level 9 :max_level 9 :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "killed" (list :params params))))

(defun nnus-group-list-ticked ()
  "List all groups containing ticked articles."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :ticked_only t :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "ticked" (list :params params))))

(defun nnus-group-list-dormant ()
  "List all groups containing dormant articles."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :dormant_only t :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "dormant" (list :params params))))

;;;###autoload
(defun nnus-group-list-persistent ()
  "List all groups containing persistent (`*') articles (`A c')."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :persistent_only t :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "persistent" (list :params params))
    (message "Listed %d group%s with persistent articles"
             (length rows) (if (= (length rows) 1) "" "s"))))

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
With prefix argument REFRESH, force a non-blocking background
`LIST NEWSGROUPS' refresh job and update when daemon events arrive."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let* ((gid (nnus-group-row-gid row))
           (name (nnus-group-row-name row))
           (res (car (nnus-ipc-call
                      "group.describe"
                      (list :groups (vector gid)
                            :refresh (if refresh t :false)))))
           (rows (plist-get res :rows))
           (jobs (plist-get res :jobs))
           (skipped (plist-get res :refresh_skipped))
           (entry (and (vectorp rows) (> (length rows) 0)
                       (aref rows 0)))
           (desc (and entry (aref entry 1)))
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
                   (frows (plist-get fresh :rows))
                   (fent (and (vectorp frows) (> (length frows) 0)
                              (aref frows 0))))
              (setq desc (and fent (aref fent 1))
                    has-jobs nil)))))
      (when (stringp desc)
        (aset row 10 desc)
        (nnus-window-request-refresh (current-buffer) 0.01))
      (cond
       (has-jobs
        (message "%s: %s (refreshing in background...)"
                 name (or desc "(fetching...)")))
       ((equal skipped "cold_auth")
        (message "%s: %s (cached; C-u to refresh)"
                 name (or desc "(no description)")))
       (t
        (message "%s: %s" name (or desc "(no description)")))))))

(defun nnus-group--apply-description-rows (rows)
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

(defun nnus-group-describe-all-groups (&optional refresh)
  "Fetch descriptions for all groups and display them.
With prefix argument REFRESH, dispatch a non-blocking background
`LIST NEWSGROUPS' job and refresh `*nnus-group*' asynchronously."
  (interactive "P")
  (let* ((res (car (nnus-ipc-call
                    "group.describe"
                    (list :groups "all"
                          :refresh (if refresh t :false)))))
         (rows (plist-get res :rows))
         (jobs (plist-get res :jobs))
         (skipped (plist-get res :refresh_skipped))
         (updated (nnus-group--apply-description-rows rows))
         (has-jobs (and (vectorp jobs) (> (length jobs) 0))))
    (setq nnus-group-show-descriptions t)
    (when (and has-jobs
               (nnus-ipc-should-wait-p
                (and refresh t) (zerop updated)))
      (let ((wait (nnus-ipc-wait-jobs
                   jobs nil "Fetching group descriptions")))
        (when (eq (plist-get wait :status) 'done)
          (let ((fresh (car (nnus-ipc-call
                             "group.describe"
                             (list :groups "all" :refresh :false)))))
            (setq updated (nnus-group--apply-description-rows
                           (plist-get fresh :rows))
                  has-jobs nil)))))
    (when has-jobs
      (setq nnus-group--status "fetching descriptions..."))
    (when (derived-mode-p 'textui-mode)
      (nnus-window-refresh-preserving-anchor (current-buffer)))
    (cond
     (has-jobs
      (message
       "Showing %d cached descriptions (refreshing in background)"
       updated))
     ((equal skipped "cold_auth")
      (message
       "Updated %d cached descriptions (cold auth skipped; C-u M-d)"
       updated))
     (t
      (message "Updated %d group description%s"
               updated (if (= updated 1) "" "s"))))))

(defun nnus-group-describe-briefly ()
  "Display a one-line summary of common group buffer commands."
  (interactive)
  (message
   "n/p:unread N/P:group l/L:list g/M-g:sync C-c C-d:desc z:suspend q:quit"))

(defun nnus-group-version ()
  "Display the nnus version string in the echo area."
  (interactive)
  (message "nnus %s" (or (bound-and-true-p nnus-version) "0.2.0")))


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

(defun nnus-group--open-row-summary
    (row &optional all ephemeral no-switch select-first)
  "Enter `*nnus-summary*' for group ROW with prefix ALL and EPHEMERAL.
When NO-SWITCH is nil and `*nnus-summary*' is already open for ROW
without an explicit ALL prefix, simply switch to the existing buffer.
When SELECT-FIRST is non-nil, auto-display the landing article."
  (let* ((gid (nnus-group-row-gid row))
         (name (nnus-group-row-name row))
         (unread (nnus-group-row-unread row))
         (ticked (nnus-group-row-ticked row))
         (total (nnus-group-row-total row))
         (existing (get-buffer "*nnus-summary*")))
    (if (and (not no-switch)
             (not all)
             (not ephemeral)
             (buffer-live-p existing)
             (eql (nnus-summary-current-gid existing) gid))
        (let ((win (nnus-window-display-in-role existing nil)))
          (select-window win)
          existing)
      (let ((sel (nnus-summary-resolve-selection
                  name unread ticked total all ephemeral))
            (kind (nnus-group-row-kind row)))
        (when sel
          (nnus-summary-open :group gid
                             :all (plist-get sel :all)
                             :last (plist-get sel :last)
                             :ephemeral ephemeral
                             :mode (when (memq kind '(2 3)) 'flat)
                             :return-to 'group
                             :select-first select-first))))))

(defun nnus-group-select-group (&optional all)
  "Select the newsgroup at point without auto-selecting an article.
With prefix argument ALL, include already-read articles; a positive
numeric ALL fetches the latest N articles and a negative numeric ALL
fetches the oldest N articles."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row all nil nil nil)))

(defun nnus-group-read-group (&optional all no-article)
  "Read news in the newsgroup at point.
Prefix argument ALL follows the same rules as
`nnus-group-select-group'.  Unless NO-ARTICLE is non-nil, auto-select
the first unread article when `nnus-summary-auto-select-first' is
non-nil."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary
     row all nil t
     (and (not no-article)
          (if (boundp 'nnus-summary-auto-select-first)
              nnus-summary-auto-select-first
            t)))))

(defun nnus-group-visible-select-group (&optional all)
  "Select the current group without hiding already-read articles.
Optional numeric prefix ALL limits to the N latest or oldest articles."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row (or all '(4)) nil t)))

(defun nnus-group-quick-select-group (&optional all)
  "Select the current group quickly, skipping extra hooks.
Optional prefix argument ALL selects read or N articles."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row all nil t)))

(defun nnus-group-select-group-ephemerally (&optional all)
  "Select the current group ephemerally without updating marks.
Optional prefix argument ALL selects read or N articles."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row all t t)))

(defun nnus-group-read-ephemeral-group (server group &optional all)
  "Open GROUP on SERVER as an ephemeral Summary view.
With prefix argument ALL, include already-read articles or select N
articles."
  (interactive
   (let* ((sres (car (nnus-ipc-call "server.list")))
          (srows (plist-get sres :rows))
          (snames (if (vectorp srows)
                      (cl-loop for i below (length srows)
                               collect (aref (aref srows i) 2))
                    nil))
          (srv (completing-read "Server: " snames nil nil nil nil
                                (car snames)))
          (grp (read-string (format "Ephemeral group on %s: " srv))))
     (list srv grp current-prefix-arg)))
  (when (string-empty-p (string-trim group))
    (user-error "Group name must not be empty"))
  (let ((last (and (integerp all) (/= all 0) all)))
    (nnus-summary-open :server (string-trim server)
                       :group-name (string-trim group)
                       :all (or (not (null all)) t)
                       :last last
                       :ephemeral t
                       :return-to 'group)))

(defun nnus-group-marked-gids ()
  "Return process-marked group IDs in displayed buffer order, or nil."
  (and (hash-table-p nnus-group--process-marks)
       (> (hash-table-count nnus-group--process-marks) 0)
       (cl-loop for row in nnus-group--rows
                for gid = (nnus-group-row-gid row)
                when (gethash gid nnus-group--process-marks)
                collect gid)))

(defun nnus-mouse-pick-group (event)
  "Select the newsgroup clicked by mouse EVENT."
  (interactive "e")
  (mouse-set-point event)
  (when-let* ((gid (nnus-group-gid-at-point)))
    (nnus-group-goto-gid gid))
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
         (idx (nnus-group--row-index (nnus-group-gid-at-point))))
    (unless idx
      (user-error "No group on current line"))
    (let* ((slice (cl-subseq nnus-group--rows
                             idx
                             (min (length nnus-group--rows)
                                  (+ idx count))))
           (gids (vconcat (mapcar #'nnus-group-row-gid slice)))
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
  (run-hooks 'nnus-before-exit-hook)
  (nnus-window-suspend))

(defun nnus-group-exit ()
  "Quit nnus, close all nnus buffers, and restore prior windows."
  (interactive)
  (run-hooks 'nnus-before-exit-hook)
  (nnus-window-quit))

(defun nnus-group-quit ()
  "Quit nnus immediately and restore prior windows."
  (interactive)
  (run-hooks 'nnus-before-exit-hook)
  (nnus-window-quit))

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

(defun nnus-group-restart ()
  "Reconnect to `nnusd' and reload the current group listing."
  (interactive)
  (nnus-ipc-reconnect)
  (let ((rows (nnus-group-reload)))
    (run-hooks 'nnus-group-after-reload-hook)
    (message "Reconnected to nnusd and reloaded %d groups"
             (length rows))))

;;;; Process marks, group management, sorting, and catch-up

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

(defun nnus-group--rows-in-region (beg end &optional exclude-point)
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
             (idx (nnus-group--row-index (nnus-group-gid-at-point))))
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

(defun nnus-group-mark-group (&optional n)
  "Add session process mark to N groups starting at point."
  (interactive "p")
  (let* ((tbl (nnus-group-ensure-process-marks))
         (count (or n 1))
         (step (if (< count 0) -1 1)))
    (dotimes (_ (abs count))
      (when-let* ((gid (nnus-group-gid-at-point)))
        (puthash gid t tbl)
        (nnus-group--move-matching step #'identity)))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))))

(defun nnus-group-unmark-group (&optional n)
  "Remove session process mark from N groups starting at point."
  (interactive "p")
  (let* ((tbl (nnus-group-ensure-process-marks))
         (count (or n 1))
         (step (if (< count 0) -1 1)))
    (dotimes (_ (abs count))
      (when-let* ((gid (nnus-group-gid-at-point)))
        (remhash gid tbl)
        (nnus-group--move-matching step #'identity)))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))))

(defun nnus-group-unmark-all-groups ()
  "Clear all session process marks in `*nnus-group*'."
  (interactive)
  (nnus-group-clear-process-marks)
  (when (derived-mode-p 'textui-mode)
    (textui-refresh (current-buffer)))
  (message "Cleared all group process marks"))

(defun nnus-group-mark-buffer ()
  "Process-mark all currently displayed groups in `*nnus-group*'."
  (interactive)
  (let ((tbl (nnus-group-ensure-process-marks)))
    (dolist (row nnus-group--rows)
      (puthash (nnus-group-row-gid row) t tbl))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Marked %d group%s"
             (length nnus-group--rows)
             (if (= (length nnus-group--rows) 1) "" "s"))))

(defun nnus-group-mark-regexp (regexp)
  "Process-mark all displayed groups whose names match REGEXP."
  (interactive "sMark groups matching regexp: ")
  (let ((tbl (nnus-group-ensure-process-marks))
        (count 0))
    (dolist (row nnus-group--rows)
      (when (string-match-p regexp (nnus-group-row-name row))
        (puthash (nnus-group-row-gid row) t tbl)
        (setq count (1+ count))))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Marked %d matching group%s"
             count (if (= count 1) "" "s"))))

(defun nnus-group-mark-region (beg end)
  "Process-mark all displayed groups in the region BEG..END."
  (interactive "r")
  (let ((tbl (nnus-group-ensure-process-marks))
        (gids (nnus-group--rows-in-region beg end nil)))
    (dolist (gid gids)
      (puthash gid t tbl))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Marked %d group%s in region"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-group-universal-argument (&optional arg)
  "Execute the next key command on all process/prefix target groups.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (keys (read-key-sequence-vector "Execute on marked groups: "))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (nnus-group-clear-process-marks gids)
    (dolist (gid gids)
      (when (nnus-group-goto-gid gid)
        (let ((current-prefix-arg nil))
          (call-interactively cmd))))))

(defun nnus-group--apply-level-updates (pairs)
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

(defun nnus-group-toggle-subscription-at-point (&optional arg)
  "Toggle subscription (levels 3 and 6) on process/prefix groups.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "group.level"
                    (list :targets (vconcat gids) :toggle t))))
         (rows (plist-get res :rows)))
    (nnus-group-clear-process-marks gids)
    (nnus-group--apply-level-updates rows)
    (message "Toggled subscription for %d group%s"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-group-toggle-subscription (group)
  "Prompt for GROUP and toggle its subscription level."
  (interactive
   (let* ((all (nnus-group-query-rows
                '(:min_level 1 :max_level 9 :with_desc t)))
          (names (mapcar #'nnus-group-row-name all)))
     (list (completing-read "Toggle subscription for group: "
                            names nil t))))
  (let* ((all (nnus-group-query-rows
               '(:min_level 1 :max_level 9 :with_desc t)))
         (row (seq-find (lambda (r)
                          (equal (nnus-group-row-name r) group))
                        all)))
    (unless row
      (user-error "No such group: %s" group))
    (let* ((gid (nnus-group-row-gid row))
           (res (car (nnus-ipc-call
                      "group.level"
                      (list :targets (vector gid) :toggle t))))
           (pairs (plist-get res :rows))
           (new-lv (and (vectorp pairs) (> (length pairs) 0)
                        (aref (aref pairs 0) 1))))
      (when new-lv
        (aset row 1 new-lv))
      (if (and nnus-group--index (gethash gid nnus-group--index))
          (nnus-group--apply-level-updates pairs)
        (nnus-group-set-rows
         (append nnus-group--rows (list row)) nil nil gid))
      (message "%s is now at level %s" group (or new-lv "?")))))

(defun nnus-group-set-current-level (level &optional arg)
  "Set subscription LEVEL (1-9) on process/prefix target groups.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive
   (list (read-number "New group level (1-9): " 3)
         current-prefix-arg))
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "group.level"
                    (list :targets (vconcat gids) :level level))))
         (rows (plist-get res :rows)))
    (nnus-group-clear-process-marks gids)
    (nnus-group--apply-level-updates rows)
    (message "Set level %d on %d group%s"
             level (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-group-remove-killed-rows (killed-vec)
  "Remove KILLED-VEC group IDs from `*nnus-group*' and refresh."
  (let ((killed (make-hash-table :test 'eql))
        (cur-idx (or (nnus-group--row-index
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

(defun nnus-group-kill-group (&optional arg)
  "Kill process/prefix target groups (level 9) onto daemon kill ring.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "group.kill"
                    (list :targets (vconcat gids)))))
         (killed (plist-get res :killed)))
    (nnus-group-remove-killed-rows killed)
    (message "Killed %d group%s"
             (length killed) (if (= (length killed) 1) "" "s"))))

(defun nnus-group-kill-region (beg end)
  "Kill groups in region BEG..END, excluding the group at point."
  (interactive "r")
  (let ((gids (nnus-group--rows-in-region beg end t)))
    (unless gids
      (user-error "No groups in region to kill"))
    (let* ((res (car (nnus-ipc-call
                      "group.kill"
                      (list :targets (vconcat gids)))))
           (killed (plist-get res :killed)))
      (nnus-group-remove-killed-rows killed)
      (message "Killed %d group%s in region"
               (length killed) (if (= (length killed) 1) "" "s")))))

(defun nnus-group-kill-all-zombies ()
  "Kill all zombie groups (level 8) onto the daemon kill ring."
  (interactive)
  (let* ((res (car (nnus-ipc-call "group.kill" '(:level 8))))
         (killed (plist-get res :killed)))
    (nnus-group-remove-killed-rows killed)
    (message "Killed %d zombie group%s"
             (length killed) (if (= (length killed) 1) "" "s"))))

(defun nnus-group-kill-level (level)
  "Kill all groups currently at subscription LEVEL."
  (interactive "nKill all groups on level (1-9): ")
  (let* ((res (car (nnus-ipc-call
                    "group.kill" (list :level level))))
         (killed (plist-get res :killed)))
    (nnus-group-remove-killed-rows killed)
    (message "Killed %d group%s on level %d"
             (length killed) (if (= (length killed) 1) "" "s")
             level)))

(defun nnus-group-yank-group (&optional count)
  "Yank COUNT most recently killed groups before the current group."
  (interactive "p")
  (let* ((n (max 1 (or count 1)))
         (before (nnus-group-gid-at-point))
         (params (if before
                     (list :before before :count n)
                   (list :count n)))
         (res (car (nnus-ipc-call "group.yank" params)))
         (yanked (plist-get res :rows)))
    (if (or (null yanked) (= (length yanked) 0))
        (message "Group kill ring is empty")
      (let* ((all (nnus-group-query-rows
                   '(:min_level 1 :max_level 9 :with_desc t)))
             (by-id (nnus-group--rebuild-index all))
             (yank-ids (make-hash-table :test 'eql))
             (restored nil))
        (dotimes (i (length yanked))
          (let ((gid (aref (aref yanked i) 0)))
            (puthash gid t yank-ids)
            (when-let* ((row (gethash gid by-id)))
              (push row restored))))
        (setq restored (nreverse restored))
        (let* ((base (seq-remove
                      (lambda (r)
                        (gethash (nnus-group-row-gid r) yank-ids))
                      nnus-group--rows))
               (pos (if before
                        (or (cl-position before base
                                         :key #'nnus-group-row-gid
                                         :test #'eql)
                            (length base))
                      (length base)))
               (merged (append (cl-subseq base 0 pos)
                               restored
                               (cl-subseq base pos)))
               (focus (and restored
                           (nnus-group-row-gid (car restored)))))
          (nnus-group-set-rows merged nil nil focus)
          (message "Yanked %d group%s"
                   (length restored)
                   (if (= (length restored) 1) "" "s")))))))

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

(defun nnus-group-transpose-groups (&optional n)
  "Move the current group up N places (down if N is negative)."
  (interactive "p")
  (let ((gid (nnus-group-gid-at-point))
        (delta (- (or n 1))))
    (unless gid
      (user-error "No group on current line"))
    (let* ((res (car (nnus-ipc-call
                      "group.move"
                      (list :group_id gid :delta delta))))
           (order (plist-get res :rows)))
      (nnus-group-apply-order order gid))))

(defun nnus-group--sort-by (by reverse &optional selected-only arg)
  "Sort groups by key BY (symbol or string), reversing when REVERSE.
When SELECTED-ONLY is non-nil, restrict sorting to process/prefix
target groups resolved with ARG."
  (let* ((key (if (symbolp by) (symbol-name by) by))
         (targets (when selected-only
                    (nnus-group-work-groups arg)))
         (params (if targets
                     (list :by key
                           :reverse (if reverse t :false)
                           :targets (vconcat targets))
                   (list :by key
                         :reverse (if reverse t :false))))
         (res (car (nnus-ipc-call "group.sort" params)))
         (order (plist-get res :rows)))
    (when targets
      (nnus-group-clear-process-marks targets))
    (nnus-group-apply-order order)
    (message "Sorted %s by %s%s"
             (if targets
                 (format "%d selected groups" (length targets))
               "groups")
             key (if reverse " (reversed)" ""))))

(defun nnus-group-sort-groups (&optional reverse)
  "Sort all groups using `nnus-group-default-sort'.
With prefix argument REVERSE, invert the sort order."
  (interactive "P")
  (nnus-group--sort-by nnus-group-default-sort reverse nil))

(defun nnus-group-sort-groups-by-alphabet (&optional reverse)
  "Sort all groups alphabetically by name (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "alphabet" reverse nil))

(defun nnus-group-sort-groups-by-real-name (&optional reverse)
  "Sort all groups by unprefixed real name (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "real-name" reverse nil))

(defun nnus-group-sort-groups-by-unread (&optional reverse)
  "Sort all groups by unread count (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "unread" reverse nil))

(defun nnus-group-sort-groups-by-level (&optional reverse)
  "Sort all groups by subscription level (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "level" reverse nil))

(defun nnus-group-sort-groups-by-method (&optional reverse)
  "Sort all groups by server/method name (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "method" reverse nil))

(defun nnus-group-sort-groups-by-rank (&optional reverse)
  "Sort all groups by rank (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "rank" reverse nil))

(defun nnus-group-sort-selected-groups (&optional arg)
  "Sort process/prefix target groups using `nnus-group-default-sort'.
Optional prefix ARG selects target groups or reverses when raw."
  (interactive "P")
  (nnus-group--sort-by nnus-group-default-sort nil t arg))

(defun nnus-group-sort-selected-groups-by-alphabet (&optional arg)
  "Sort process/prefix target groups alphabetically with ARG."
  (interactive "P")
  (nnus-group--sort-by "alphabet" nil t arg))

(defun nnus-group-sort-selected-groups-by-real-name (&optional arg)
  "Sort process/prefix target groups by real name with ARG."
  (interactive "P")
  (nnus-group--sort-by "real-name" nil t arg))

(defun nnus-group-sort-selected-groups-by-unread (&optional arg)
  "Sort process/prefix target groups by unread count with ARG."
  (interactive "P")
  (nnus-group--sort-by "unread" nil t arg))

(defun nnus-group-sort-selected-groups-by-level (&optional arg)
  "Sort process/prefix target groups by level with ARG."
  (interactive "P")
  (nnus-group--sort-by "level" nil t arg))

(defun nnus-group-sort-selected-groups-by-method (&optional arg)
  "Sort process/prefix target groups by server/method with ARG."
  (interactive "P")
  (nnus-group--sort-by "method" nil t arg))

(defun nnus-group-sort-selected-groups-by-rank (&optional arg)
  "Sort process/prefix target groups by rank with ARG."
  (interactive "P")
  (nnus-group--sort-by "rank" nil t arg))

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

(defun nnus-group-catchup-current (&optional arg)
  "Mark all unread articles in target groups read, preserving ticks.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (n (nnus-group-run-catchup gids nil nil)))
    (message "Caught up %d group%s" n (if (= n 1) "" "s"))))

(defun nnus-group-catchup-current-all (&optional arg)
  "Mark all articles including ticked and dormant read in targets.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (n (nnus-group-run-catchup gids t nil)))
    (message "Caught up all articles in %d group%s"
             n (if (= n 1) "" "s"))))

(defun nnus-group-clear-data (&optional arg)
  "Clear all user marks and read ranges in process/prefix groups.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let ((gids (nnus-group-work-groups arg)))
    (when (or (not nnus-group-confirm-clear-data)
              (not (called-interactively-p 'interactive))
              (y-or-n-p
               (format "Clear all marks and read data for %d group%s? "
                       (length gids)
                       (if (= (length gids) 1) "" "s"))))
      (let ((n (nnus-group-run-catchup gids nil t)))
        (message "Cleared marks in %d group%s"
                 n (if (= n 1) "" "s"))))))

;;;; Local expiry and declarative Agent policy commands (`C-c C-x', `J *')

;;;###autoload
(defun nnus-group-expire-articles (&optional arg)
  "Run local cache expiry and compaction on process/prefix groups.
Optional prefix ARG selects target groups via process/prefix rules.
Submits an asynchronous background `expire.run' job in `nnusd' and
returns immediately without blocking Emacs."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "expire.run"
                    (list :groups (vconcat gids)
                          :now :false
                          :compact t
                          :sync :false))))
         (job (plist-get res :job)))
    (nnus-group-clear-process-marks gids)
    (when job
      (setq nnus-group--status (format "expire job #%d" job))
      (nnus-window-request-refresh (current-buffer) 0.01))
    (message "Started local expiry for %d group%s%s"
             (length gids)
             (if (= (length gids) 1) "" "s")
             (if job (format " (job #%d)" job) ""))
    res))

;;;###autoload
(defun nnus-group-expire-all-groups ()
  "Run local cache expiry and compaction across all groups.
Submits an asynchronous background `expire.run' job in `nnusd' and
returns immediately without blocking Emacs."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "expire.run"
                    '(:groups "all" :now :false
                              :compact t :sync :false))))
         (job (plist-get res :job)))
    (when job
      (setq nnus-group--status (format "expire-all job #%d" job))
      (nnus-window-request-refresh (current-buffer) 0.01))
    (message "Started local expiry for all groups%s"
             (if job (format " (job #%d)" job) ""))
    res))

(defun nnus-group--reload-async (buf &optional keep-gid)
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

;;;###autoload
(defun nnus-group-make-rss-group (url &optional name)
  "Subscribe to an RSS, Atom, or JSON Feed group at URL (`G R').
URL may be an `https://' or `http://' feed or website address (with
HTML `<link rel=\"alternate\">' auto-discovery), or an explicit local
`file://' path.  By default, the feed's discovered `<title>' becomes
the group name; with prefix argument (`C-u G R'), also prompt for an
explicit group NAME.  Dispatches `feed.add' asynchronously without
blocking Emacs and refreshes `*nnus-group*' as discovery and polling
complete."
  (interactive
   (let* ((raw-url (read-string "Feed URL or path: "))
          (raw-name (when current-prefix-arg
                      (read-string
                       "Feed group name (empty for feed title): "))))
     (list raw-url raw-name)))
  (let ((trimmed-url (string-trim (or url "")))
        (trimmed-name (string-trim (or name ""))))
    (when (string-empty-p trimmed-url)
      (user-error "Feed URL must not be empty"))
    (nnus-ipc-ensure-connection)
    (let* ((buf (current-buffer))
           (params (append
                    (list :url trimmed-url :sync :false)
                    (unless (string-empty-p trimmed-name)
                      (list :name trimmed-name)))))
      (nnus-group-set-status "adding feed...")
      (nnus-ipc-call-async
       "feed.add"
       params
       (lambda (res _blob)
         (let ((gid (plist-get res :group_id))
               (gname (or (plist-get res :name) trimmed-url))
               (job (plist-get res :job)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (when job
                 (nnus-group-set-status
                  (format "feed-poll job #%d" job)))
               (nnus-group--reload-async buf gid)))
           (message "Subscribed to feed `%s'%s"
                    gname
                    (if job
                        (format " (polling job #%d)" job)
                      ""))))
       (nnus-group--rpc-error-cb
        buf "feed failed" "Feed subscription failed")))))

;;;; Writable group lifecycle commands (`G m', `G r', `G DEL', `G x')

(defun nnus-group--rpc-error-cb (buf status-prefix msg-prefix)
  "Return an async RPC error callback updating BUF status and echo area.
STATUS-PREFIX prefixes the `*nnus-group*' header badge and MSG-PREFIX
prefixes the echo-area error message."
  (lambda (err)
    (let ((msg (or (and (listp err) (plist-get err :msg))
                   (format "%s" err))))
      (when (buffer-live-p buf)
        (with-current-buffer buf
          (nnus-group-set-status (format "%s: %s" status-prefix msg))))
      (message "%s: %s" msg-prefix msg))))

(defun nnus-group--writable-server-names ()
  "Return candidate writable server names from `nnusd', or `(\"local\")'."
  (let* ((res (ignore-errors (car (nnus-ipc-call "server.list"))))
         (rows (plist-get res :rows))
         (names nil))
    (when (vectorp rows)
      (dotimes (i (length rows))
        (let* ((r (aref rows i))
               (kind (aref r 1))
               (name (aref r 2)))
          (when (member kind '("local" "maildir" "imap"))
            (push name names)))))
    (or (nreverse names) '("local"))))

;;;###autoload
(defun nnus-group-make-group (name &optional server level)
  "Create a writable group or folder NAME on SERVER (`G m').
SERVER defaults to `\"local\"' (or any configured writable Maildir or
IMAP server).  With prefix argument (`C-u G m'), also prompt for
subscription LEVEL (1..9, default 3).  Dispatches `group.create'
asynchronously without blocking Emacs and refreshes `*nnus-group*'."
  (interactive
   (let* ((raw-name (read-string "Group name: "))
          (servers (nnus-group--writable-server-names))
          (srv (completing-read
                (format "Server (default %s): " (car servers))
                servers nil nil nil nil (car servers)))
          (lvl (when current-prefix-arg
                 (read-number "Subscription level (1-9): " 3))))
     (list raw-name srv lvl)))
  (let ((gname (string-trim (or name "")))
        (sname (string-trim (or server "local"))))
    (when (string-empty-p gname)
      (user-error "Group name must not be empty"))
    (when (string-empty-p sname)
      (setq sname "local"))
    (nnus-ipc-ensure-connection)
    (let* ((buf (current-buffer))
           (params (append
                    (list :server sname :name gname)
                    (when (integerp level)
                      (list :level level)))))
      (nnus-group-set-status (format "creating %s..." gname))
      (nnus-ipc-call-async
       "group.create"
       params
       (lambda (res _blob)
         (let ((gid (plist-get res :group_id))
               (created-name (or (plist-get res :name) gname))
               (created-srv (or (plist-get res :server) sname)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (nnus-group-set-status nil)
               (nnus-group--reload-async buf gid)))
           (message "Created group `%s' on %s"
                    created-name created-srv)))
       (nnus-group--rpc-error-cb
        buf "create failed" "Create group failed")))))

;;;###autoload
(defun nnus-group-rename-group (new-name &optional gid)
  "Rename the writable group at point (or GID) to NEW-NAME (`G r').
Read-only NNTP, Feed, and built-in system groups are rejected by
`nnusd'.  Dispatches `group.rename' asynchronously without blocking
Emacs and refreshes `*nnus-group*' on completion."
  (interactive
   (let ((row (nnus-group--row-at-point)))
     (unless row
       (user-error "No group on current line"))
     (let ((old (nnus-group-row-name row)))
       (list (read-string (format "Rename %s to: " old) old)
             (nnus-group-row-gid row)))))
  (let* ((row (if gid
                  (nnus-group-row-by-gid gid)
                (nnus-group--row-at-point)))
         (target-gid (or gid (and row (nnus-group-row-gid row))))
         (trimmed (string-trim (or new-name ""))))
    (unless target-gid
      (user-error "No group on current line"))
    (when (string-empty-p trimmed)
      (user-error "New group name must not be empty"))
    (nnus-ipc-ensure-connection)
    (let ((buf (current-buffer)))
      (nnus-group-set-status (format "renaming to %s..." trimmed))
      (nnus-ipc-call-async
       "group.rename"
       (list :group_id target-gid :new_name trimmed)
       (lambda (res _blob)
         (let ((old (or (plist-get res :old_name) ""))
               (now (or (plist-get res :name) trimmed)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (nnus-group-set-status nil)
               (nnus-group--reload-async buf target-gid)))
           (message "Renamed group `%s' to `%s'" old now)))
       (nnus-group--rpc-error-cb
        buf "rename failed" "Rename group failed")))))

;;;###autoload
(defun nnus-group-delete-group (&optional force)
  "Delete the writable group or folder at point (`G DEL', `G <delete>').
With prefix argument FORCE, also delete non-empty folders and all
their articles.  Prompts for double confirmation interactively;
read-only NNTP, Feed, and built-in system groups are always rejected.
Dispatches `group.delete' asynchronously without blocking Emacs."
  (interactive "P")
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let* ((gid (nnus-group-row-gid row))
           (name (nnus-group-row-name row))
           (force-p (and force t))
           (buf (current-buffer)))
      (when (or (not (called-interactively-p 'interactive))
                (and (yes-or-no-p
                      (format
                       "Delete group `%s'%s? "
                       name
                       (if force-p " and ALL its articles" "")))
                     (yes-or-no-p
                      (format
                       "Really permanently delete `%s'? " name))))
        (nnus-ipc-ensure-connection)
        (nnus-group-set-status (format "deleting %s..." name))
        (nnus-ipc-call-async
         "group.delete"
         (list :group_id gid :force (if force-p t :false))
         (lambda (_res _blob)
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (nnus-group-set-status nil)
               (nnus-group--reload-async buf)))
           (message "Deleted group `%s'" name))
         (nnus-group--rpc-error-cb
          buf "delete failed" "Delete group failed"))))))

;;;###autoload
(defun nnus-group-expunge-group ()
  "Expunge deleted messages in the writable group at point (`G x').
On Maildir groups this unlinks trashed (`:2,...T') files; on IMAP
groups it submits an asynchronous background `EXPUNGE' job without
blocking Emacs."
  (interactive)
  (let ((row (nnus-group--row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let ((gid (nnus-group-row-gid row))
          (name (nnus-group-row-name row))
          (buf (current-buffer)))
      (nnus-ipc-ensure-connection)
      (nnus-group-set-status (format "expunging %s..." name))
      (nnus-ipc-call-async
       "group.expunge"
       (list :group_id gid :sync :false)
       (lambda (res _blob)
         (let ((job (plist-get res :job))
               (expunged (or (plist-get res :expunged) 0)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (if job
                   (nnus-group-set-status
                    (format "expunge job #%d" job))
                 (nnus-group-set-status nil)
                 (nnus-group--reload-async buf gid))))
           (if job
               (message "Expunging `%s' in background (job #%d)..."
                        name job)
             (message "Expunged %d article%s in `%s'"
                      expunged (if (= expunged 1) "" "s") name))))
       (nnus-group--rpc-error-cb
        buf "expunge failed" "Expunge failed")))))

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
          ("group.descriptions"
           (let ((rows (plist-get payload :rows)))
             (when (> (nnus-group--apply-description-rows rows) 0)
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
           (run-at-time 0 nil #'nnus-group--reload-async buf))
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
                  0 nil #'nnus-group--reload-async buf)))
              ((equal state "failed")
               (setq nnus-group--status
                     (format "failed: %s" (or err "error")))
               (nnus-window-request-refresh buf)
               (when (member kind '("feed-poll" "expunge"))
                 (run-at-time
                  0 nil #'nnus-group--reload-async buf)))))))))))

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

;;;; Keymap and major mode

(defun nnus-group--make-set-map (cmd)
  "Build a sub-keymap binding the 11 group-set subkeys to CMD."
  (let ((map (define-keymap)))
    (dolist (key '("!" "?" "c" "l" "M" "m" "A" "u" "s" "z" "k"))
      (keymap-set map key cmd))
    map))

(defvar-keymap nnus-group-agent-map
  :doc "Prefix keymap for declarative Agent commands in `*nnus-group*'."
  "j" #'nnus-agent-toggle-plugged
  "o" #'nnus-agent-toggle-group-plugged
  "c" #'nnus-enter-category-buffer
  "a" #'nnus-agent-add-group
  "r" #'nnus-agent-remove-group
  "s" #'nnus-agent-fetch-session
  "u" #'nnus-agent-fetch-groups
  "Y" #'nnus-agent-synchronize-flags)

(defvar-keymap nnus-group-mode-map
  :doc "Keymap for `nnus-group-mode'."
  ;; Suppress unbound printable keys and special-mode defaults.
  "<remap> <self-insert-command>" #'undefined
  "M-u" #'undefined
  "h" #'undefined
  ;; Numeric prefix arguments and buffer bounds.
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
  "<" #'beginning-of-buffer
  ">" #'end-of-buffer
  "M-i" #'nnus-symbolic-argument
  ;; Pure-cursor movement.
  "n" #'nnus-group-next-unread-group
  "p" #'nnus-group-prev-unread-group
  "DEL" #'nnus-group-prev-unread-group
  "<delete>" #'nnus-group-prev-unread-group
  "N" #'nnus-group-next-group
  "P" #'nnus-group-prev-group
  "M-n" #'nnus-group-next-unread-group-same-level
  "M-p" #'nnus-group-prev-unread-group-same-level
  "," #'nnus-group-best-unread-group
  "." #'nnus-group-first-unread-group
  "j" #'nnus-group-jump-to-group
  ;; Subscription, level, kill, yank, and transpose.
  "u" #'nnus-group-toggle-subscription-at-point
  "U" #'nnus-group-toggle-subscription
  "C-k" #'nnus-group-kill-group
  "C-w" #'nnus-group-kill-region
  "C-y" #'nnus-group-yank-group
  "C-x C-t" #'nnus-group-transpose-groups
  "S t" #'nnus-group-toggle-subscription-at-point
  "S s" #'nnus-group-toggle-subscription
  "S l" #'nnus-group-set-current-level
  "S k" #'nnus-group-kill-group
  "S w" #'nnus-group-kill-region
  "S y" #'nnus-group-yank-group
  "S z" #'nnus-group-kill-all-zombies
  "S C-k" #'nnus-group-kill-level
  ;; Session-only process marks (`#' and `M' prefix).
  "#" #'nnus-group-mark-group
  "M-#" #'nnus-group-unmark-group
  "M-&" #'nnus-group-universal-argument
  "M m" #'nnus-group-mark-group
  "M u" #'nnus-group-unmark-group
  "M U" #'nnus-group-unmark-all-groups
  "M b" #'nnus-group-mark-buffer
  "M r" #'nnus-group-mark-regexp
  "M w" #'nnus-group-mark-region
  ;; Group sorting (`C-c C-s', `G S *', `G P *').
  "C-c C-s" #'nnus-group-sort-groups
  "G S s" #'nnus-group-sort-groups
  "G S a" #'nnus-group-sort-groups-by-alphabet
  "G S n" #'nnus-group-sort-groups-by-real-name
  "G S u" #'nnus-group-sort-groups-by-unread
  "G S l" #'nnus-group-sort-groups-by-level
  "G S m" #'nnus-group-sort-groups-by-method
  "G S r" #'nnus-group-sort-groups-by-rank
  "G P s" #'nnus-group-sort-selected-groups
  "G P a" #'nnus-group-sort-selected-groups-by-alphabet
  "G P n" #'nnus-group-sort-selected-groups-by-real-name
  "G P u" #'nnus-group-sort-selected-groups-by-unread
  "G P l" #'nnus-group-sort-selected-groups-by-level
  "G P m" #'nnus-group-sort-selected-groups-by-method
  "G P r" #'nnus-group-sort-selected-groups-by-rank
  ;; Catch-up and clear data.
  "c" #'nnus-group-catchup-current
  "C" #'nnus-group-catchup-current-all
  "M-c" #'nnus-group-clear-data
  ;; Read-only listing and composable set operations (`A' prefix).
  "t" #'nnus-topic-mode
  "^" #'nnus-group-enter-server-mode
  "B" #'nnus-group-browse-foreign-server
  "F" #'nnus-group-find-new-groups
  "b" #'nnus-group-check-bogus-groups
  "l" #'nnus-group-list-groups
  "L" #'nnus-group-list-all-groups
  "A A" #'nnus-group-list-active
  "A s" #'nnus-group-list-groups
  "A u" #'nnus-group-list-all-groups
  "A l" #'nnus-group-list-level
  "A m" #'nnus-group-list-matching
  "A M" #'nnus-group-list-all-matching
  "A a" #'nnus-group-apropos
  "A d" #'nnus-group-description-apropos
  "A k" #'nnus-group-list-killed
  "A z" #'nnus-group-list-zombies
  "A !" #'nnus-group-list-ticked
  "A ?" #'nnus-group-list-dormant
  "A c" #'nnus-group-list-persistent
  "A p" (nnus-group--make-set-map #'nnus-group-list-plus)
  "A f" (nnus-group--make-set-map #'nnus-group-list-flush)
  "A /" (nnus-group--make-set-map #'nnus-group-list-limit)
  ;; Local expiry and declarative Agent policy (`C-c C-x', `J *').
  "C-c C-x" #'nnus-group-expire-articles
  "C-c C-M-x" #'nnus-group-expire-all-groups
  "J" nnus-group-agent-map
  ;; Help and description commands (`H' and `C-c' control sequences).
  "H v" #'nnus-group-version
  "H d" #'nnus-group-describe-group
  "V" #'nnus-group-version
  "?" #'nnus-group-describe-briefly
  "M-d" #'nnus-group-describe-all-groups
  "C-c C-d" #'nnus-group-describe-group
  "C-c C-a" #'nnus-group-apropos
  "C-c C-M-a" #'nnus-group-description-apropos
  "C-c C-l" #'nnus-group-list-killed
  "C-c TAB" #'nnus-info-find-node
  "C-c C-b" #'nnus-bug
  ;; Sync commands (explicitly overriding special-mode `g').
  "g" #'nnus-group-get-new-news
  "M-g" #'nnus-group-get-new-news-this-group
  "C-c M-g" #'nnus-group-activate-all-groups
  ;; Session lifecycle commands.
  "q" #'nnus-group-exit
  "Q" #'nnus-group-quit
  "z" #'nnus-group-suspend
  "s" #'nnus-group-save-newsrc
  "R" #'nnus-group-restart
  ;; Group selection and mouse links.
  "RET" #'nnus-group-select-group
  "=" #'nnus-group-select-group
  "SPC" #'nnus-group-read-group
  "M-SPC" #'nnus-group-visible-select-group
  "M-RET" #'nnus-group-quick-select-group
  "C-M-<return>" #'nnus-group-select-group-ephemerally
  "G M" #'nnus-group-read-ephemeral-group
  "G R" #'nnus-group-make-rss-group
  "G G" #'nnus-group-read-ephemeral-search-group
  "G g" #'nnus-group-make-search-group
  "G m" #'nnus-group-make-group
  "G r" #'nnus-group-rename-group
  "G DEL" #'nnus-group-delete-group
  "G <delete>" #'nnus-group-delete-group
  "G x" #'nnus-group-expunge-group
  "<mouse-2>" #'nnus-mouse-pick-group
  "<follow-link>" 'mouse-face)

;;;###autoload
(define-derived-mode nnus-group-mode textui-mode "nnus-Group"
  "Major mode for browsing newsgroups and folders in nnus."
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

;;;###autoload
(defun nnus-group-open (&optional all-groups)
  "Connect to `nnusd' and open the `*nnus-group*' buffer.
With prefix argument ALL-GROUPS, list all groups up to
`nnus-group-default-level' including read groups."
  (interactive "P")
  (nnus-ipc-ensure-connection)
  (nnus-agent-sync-state)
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
         (rows (nnus-group-query-rows params)))
    (when (and (null rows) (not all-groups))
      (setq params all-params
            label (format "all <=%d" max-lvl)
            rows (nnus-group-query-rows params)))
    (let ((buf (nnus-window-open-role
                'group nnus-group-buffer-name
                #'nnus-group-mode #'nnus-group--render nil)))
      (with-current-buffer buf
        (when-let* ((sbuf (get-buffer "*nnus-summary*")))
          (when (fboundp 'nnus-summary-current-gid)
            (setq nnus-group--active-gid
                  (nnus-summary-current-gid sbuf))))
        (nnus-group-set-rows rows label (list :params params)))
      buf)))

(provide 'nnus-group)
;;; nnus-group.el ends here
