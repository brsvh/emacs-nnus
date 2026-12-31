;;; nnus-summary-core.el --- Summary state, options, and row primitives -*- lexical-binding: t; -*-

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

;; Core customization options, buffer-local state structure,
;; positional row accessors, formatting-context builders, row-anchor
;; helpers, and low-level daemon view lifecycle helpers for
;; `*nnus-summary*'.
;;
;; TextUI block widgets, in-place repainting, 3-window prefetch
;; caching, and mark/process RPC helpers live in
;; `nnus-summary-viewport.el'.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-summary-format)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'wid-edit)

;;;; Customization Options

(defcustom nnus-summary-large-group-threshold 200
  "Article count threshold above which entering a group prompts.
When an integer and the candidate article count exceeds this value,
prompt for how many articles to fetch, matching classic newsreader
defaults.  Set to nil to open without prompting."
  :type '(choice (const :tag "Never prompt" nil)
                 integer)
  :set (lambda (sym val)
         (nnus-util-set-optional-integer-min sym val 0))
  :group 'nnus-summary)

(defcustom nnus-summary-large-ephemeral-threshold 200
  "Article count threshold for prompting on ephemeral group entry.
Set to nil to open ephemeral groups without prompting."
  :type '(choice (const :tag "Never prompt" nil)
                 integer)
  :set (lambda (sym val)
         (nnus-util-set-optional-integer-min sym val 0))
  :group 'nnus-summary)

(defcustom nnus-summary-default-mode 'threaded
  "Default thread display layout when opening `*nnus-summary*'.
`threaded' uses thread headings plus member rows; `flat' uses
`nnus-summary-flat-style'."
  :type '(choice (const :tag "Threaded" threaded)
                 (const :tag "Flat" flat))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(threaded flat)))
  :group 'nnus-summary)

(defcustom nnus-summary-flat-style 'two-line
  "Card or row style used when `*nnus-summary*' is in `flat' mode.
`two-line' renders stacked two-line cards (default for Web Feeds and
Search views).  `single-line' renders compact single-line rows."
  :type '(choice (const :tag "Two-line cards" two-line)
                 (const :tag "Compact single-line" single-line))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(two-line single-line)))
  :group 'nnus-summary)

(defcustom nnus-summary-slot-align 'compact
  "Alignment mode for the four leading status icon slots in Summary.
`compact' omits empty status slots and packs active icons tightly on
a `2ch' grid against the content column.  `fixed' reserves a fixed
column for each of the four status slots."
  :type '(choice (const :tag "Compact right-aligned grid" compact)
                 (const :tag "Fixed four-slot columns" fixed))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(compact fixed)))
  :group 'nnus-summary)

(defcustom nnus-summary-entry-padding 0.5
  "Vertical separator height between Summary entries on GUI frames.
Measured as a multiple of line height (`0' to `2.0'), inserted once
between adjacent threads or flat entries.  Disabled automatically on
TTY frames where rows stay strictly integer lines."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-range sym val 0 2.0))
  :group 'nnus-summary)

(defcustom nnus-summary-thread-inner-padding 0
  "Vertical spacing between sibling rows inside a thread on GUI.
Measured as a multiple of line height (`0' to `2.0').  Defaults to
`0' to keep thread members compact; disabled automatically on TTY."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-range sym val 0 2.0))
  :group 'nnus-summary)

(defcustom nnus-summary-user-addresses nil
  "Own email addresses or regexp used to identify sent and direct mail.
Accepts nil, a regexp string, or a list of email address strings.
When non-nil, self-authored rows show recipient arrows and incoming
messages addressed directly to you display recipient markers."
  :type '(choice (const :tag "None" nil)
                 (regexp :tag "Address regexp")
                 (repeat :tag "Address list" string))
  :set #'nnus-util-set-address-matcher
  :group 'nnus-summary)

(defcustom nnus-summary-default-sort 'activity
  "Default sort order when opening `*nnus-summary*'."
  :type '(choice (const :tag "Most recent activity" activity)
                 (const :tag "Date" date)
                 (const :tag "Article number" artnum))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(activity date artnum)))
  :group 'nnus-summary)

(defcustom nnus-summary-date-format "%Y-%m-%d"
  "Format string passed to `format-time-string' for Summary dates.
Used when `nnus-summary-date-style' is set to `custom'."
  :type 'string
  :group 'nnus-summary)

(defcustom nnus-summary-goto-unread t
  "Controls unread stepping after marking articles read or expirable.
When t, advance to the next unread article.  When `never' or nil,
move to the immediately adjacent row instead."
  :type '(choice (const :tag "Advance to next unread" t)
                 (const :tag "Never skip read articles" never)
                 (const :tag "Adjacent row" nil))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(t never nil)))
  :group 'nnus-summary)

(defcustom nnus-summary-confirm-catchup t
  "When non-nil, ask confirmation before catching up a whole group."
  :type 'boolean
  :group 'nnus-summary)

(defcustom nnus-summary-process-mark-toggle nil
  "When non-nil, `#' toggles an existing process mark off."
  :type 'boolean
  :group 'nnus-summary)

(defcustom nnus-summary-auto-select-first t
  "When non-nil, entering a group with `SPC' opens the first unread."
  :type 'boolean
  :group 'nnus-summary)

(defcustom nnus-summary-end-of-article-action 'next-unread
  "Action when paging past the end of an article with `SPC'.
`next-unread' selects the next unread article (or next adjacent row
when `nnus-summary-goto-unread' is `never').  `next-article' selects
the immediately following row regardless of read state.  `stop' stays
at the end of the current article."
  :type '(choice (const :tag "Select next unread article" next-unread)
                 (const :tag "Select next article" next-article)
                 (const :tag "Stop at end of message" stop))
  :set (lambda (sym val)
         (nnus-util-set-choice
          sym val '(next-unread next-article stop)))
  :group 'nnus-summary)

(defcustom nnus-summary-pipe-output-default-command nil
  "Default shell command used by `nnus-summary-pipe-output' (`|').
When nil, prompt interactively for the command."
  :type '(choice (const :tag "Prompt each time" nil)
                 string)
  :group 'nnus-summary)

(defcustom nnus-summary-refer-thread-limit 500
  "Maximum number of articles fetched by `nnus-summary-refer-thread'.
Set to t for no practical limit."
  :type '(choice (const :tag "Unlimited" t)
                 integer)
  :set (lambda (sym val)
         (nnus-util-set-optional-integer-min sym val 1 t))
  :group 'nnus-summary)

(defcustom nnus-summary-refer-thread-use-search nil
  "When non-nil, `A T' includes thread replies across the server.
A non-numeric prefix argument (`C-u A T') toggles this choice for
the current invocation."
  :type 'boolean
  :group 'nnus-summary)

(defcustom nnus-summary-extra-headers '("To" "Cc" "Keywords")
  "List of extra header names offered by completion for `/ x' and sort."
  :type '(repeat string)
  :group 'nnus-summary)

(defcustom nnus-summary-hide-killed-threads t
  "When non-nil, `T k' hides killed or expirable subthreads."
  :type 'boolean
  :group 'nnus-summary)

(defcustom nnus-summary-date-style 'smart
  "Date formatting style for `*nnus-summary*' rows.
`smart' shows `HH:MM' for today, `Mon DD' for this year, and
`YYYY-MM-DD' for older years.  `relative' shows compact ages (`5m',
`3h', `4d').  `iso' always formats `YYYY-MM-DD'.  `custom' uses
`nnus-summary-date-format'."
  :type '(choice (const :tag "Smart adaptive" smart)
                 (const :tag "Relative age" relative)
                 (const :tag "ISO YYYY-MM-DD" iso)
                 (const :tag "Custom format string" custom))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(smart relative iso custom)))
  :group 'nnus-summary)

(defcustom nnus-summary-author-style 'name-or-address
  "Author display style for `*nnus-summary*' rows.
`name-or-address' displays the RFC 5322 display name when present or
the email address otherwise.  `name-only' shortens bare addresses to
their local part.  `address-only' always shows the email address."
  :type '(choice (const :tag "Display name or address" name-or-address)
                 (const :tag "Display name only" name-only)
                 (const :tag "Email address only" address-only))
  :set (lambda (sym val)
         (nnus-util-set-choice
          sym val '(name-or-address name-only address-only)))
  :group 'nnus-summary)

(defcustom nnus-summary-thread-guide-style 'auto
  "Thread tree guide style for `*nnus-summary*' rows.
`auto' uses Unicode box-drawing guides on graphical frames and ASCII
guides on terminals.  `unicode' and `ascii' force their respective
styles.  `compact' narrows guide indentation for narrow windows."
  :type '(choice (const :tag "Automatic (Unicode/ASCII)" auto)
                 (const :tag "Unicode box drawing" unicode)
                 (const :tag "ASCII guides" ascii)
                 (const :tag "Compact guides" compact))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(auto unicode ascii compact)))
  :group 'nnus-summary)

(defcustom nnus-summary-scroll-margin 2
  "Context rows kept visible above or below point during line motion.
Set to 0 to scroll only when point reaches the window edge."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 0))
  :group 'nnus-summary)

(defvar-local nnus-summary-display-predicate nil
  "Optional buffer-local display predicate overriding group params.
Used by `nnus-summary-limit-to-display-predicate' (`/ p') when
non-nil.  Accepts strings (`\"all\"', `\"default\"', `\"unread\"',
`\"ticked\"', etc.), integers, or combinator vectors such as
`[\"or\" \"ticked\" \"replied\"]'.")

(defvar nnus-summary-buffer-name "*nnus-summary*"
  "Name of the nnus Summary buffer.")

(defconst nnus-summary-async-view-threshold 5000
  "Row-count threshold above which heavy view ops run asynchronously.")

;;;; Buffer-local Summary View State

(cl-defstruct (nnus-summary-state
               (:constructor nnus-summary-make-state)
               (:conc-name nnus-summary-s-)
               (:copier nil))
  "Internal per-buffer rendering, cache, and sequence state for Summary."
  (open-seq 0)
  (search-seq 0)
  (view-op-seq 0)
  (server-name "")
  (server-kind "nntp")
  (group-kind nil)
  (read-only nil)
  (last-sync nil)
  (all nil)
  (last nil)
  (ephemeral nil)
  (search-scope nil)
  (search-partial nil)
  (search-unindexed 0)
  (search-truncated nil)
  (search-like-fallback nil)
  (writeback-pending 0)
  (writeback-failed 0)
  (guides [])
  (thread-meta nil)
  (labels nil)
  (recipients nil)
  (revisions nil)
  (updated nil)
  (rsv nil)
  (row-spans [])
  (leading-w 8)
  (banner-lines 0)
  (rendered-snap nil)
  (rendered-active-aid nil)
  (rendered-layout nil)
  (current-overlays nil)
  (window-cache nil)
  (row-cache nil)
  (row-cache-sig nil)
  (pending-render nil)
  (resize-timer nil)
  (oplog-refresh-timer nil)
  (expanded-config nil)
  (header-widget nil)
  (rows-widget nil)
  (footer-widget nil)
  (last-page-h nil)
  (include-ticked nil)
  (include-dormant nil)
  (limit-label "")
  (article-history nil)
  (last-search-regexp nil)
  (closed nil))

(defvar-local nnus-summary-st nil
  "Buffer-local `nnus-summary-state' struct for `*nnus-summary*'.")

(defsubst nnus-summary-st (&optional buffer)
  "Return `nnus-summary-state' for BUFFER (creating it when nil)."
  (if buffer
      (with-current-buffer buffer
        (or nnus-summary-st
            (setq nnus-summary-st (nnus-summary-make-state))))
    (or nnus-summary-st
        (setq nnus-summary-st (nnus-summary-make-state)))))

(defvar-local nnus-summary-view nil
  "Active daemon view handle (`VHANDLE') for this buffer.")

(defvar-local nnus-summary-snap 0
  "Currently displayed snapshot version number.")

(defvar-local nnus-summary-snap-next nil
  "Newer snapshot version announced by `view.grew', or nil.")

(defvar-local nnus-summary-pending-new 0
  "Count of new articles announced by `view.grew' since last adopt.")

(defvar-local nnus-summary-gid nil
  "Group ID (`gid') currently viewed in this buffer.")

(defvar-local nnus-summary-group-name ""
  "Display name of the group currently viewed.")

(defvar-local nnus-summary-layout-mode 'threaded
  "Current Summary layout mode (`threaded' or `flat').")

(defvar-local nnus-summary-sort 'activity
  "Current Summary sort order (`activity', `date', or `artnum').")

(defvar-local nnus-summary-return-to 'group
  "Origin view to restore on exit (`group', `server', or `browse').")

(defvar-local nnus-summary-search-query nil
  "Active search query string for search views, or nil.")

(defvar-local nnus-summary-origins nil
  "Vector of `[GID GROUP ARTNUM]' origin metadata for current slice.")

(defvar-local nnus-summary-total 0
  "Total visible rows in the active daemon snapshot.")

(defvar-local nnus-summary-unread 0
  "Total unread articles in the active daemon snapshot.")

(defvar-local nnus-summary-unseen 0
  "Total unseen articles in the active daemon snapshot.")

(defvar-local nnus-summary-sync-job nil
  "Active background sync job ID for this group, or nil.")

(defvar-local nnus-summary-refer-pending nil
  "Non-nil while an asynchronous `article.refer' RPC is in flight.")

(defvar-local nnus-summary-status nil
  "Optional transient header banner string (e.g. syncing status).")

(defvar-local nnus-summary-rows []
  "Vector of Summary row vectors currently rendered in the viewport.")

(defvar-local nnus-summary-start-index 0
  "Zero-based snapshot index of the first row in `nnus-summary-rows'.")

(defvar-local nnus-summary-anchor-aid nil
  "Article ID (`aid') currently under point.")

(defvar-local nnus-summary-anchor-index 0
  "Zero-based snapshot index of the article currently under point.")

(defvar-local nnus-summary-symbolic-arg nil
  "Symbolic prefix argument set by `nnus-symbolic-argument'.")

(defvar-local nnus-summary-process-count 0
  "Number of currently process-marked (`#') articles in this view.")

(defvar-local nnus-summary-limit-depth 0
  "Depth of the active Summary limit stack (`/' push, `/ w' pop).")

(defvar-local nnus-summary-sort-label ""
  "Short badge describing the active non-default sort, or empty.")

(defvar-local nnus-summary-current-article nil
  "Article ID (`aid') currently selected for reading, or nil.")

;;;; Positional Row Accessors (10-col and 12-col Wire Compatible)

(defsubst nnus-summary-row-aid (row)
  "Return `aid' from Summary positional ROW."
  (aref row 0))

(defsubst nnus-summary-row-depth (row)
  "Return thread depth from Summary positional ROW."
  (aref row 1))

(defsubst nnus-summary-row-tflags (row)
  "Return packed `tflags' from Summary positional ROW."
  (aref row 2))

(defsubst nnus-summary-row-mflags (row)
  "Return `mflags' bitmask from Summary positional ROW."
  (aref row 3))

(defsubst nnus-summary-row-date (row)
  "Return Unix timestamp from Summary positional ROW."
  (aref row 4))

(defsubst nnus-summary-row-lines (row)
  "Return line count from Summary positional ROW."
  (aref row 5))

(defsubst nnus-summary-row-author (row)
  "Return author string from Summary positional ROW."
  (aref row 6))

(defsubst nnus-summary-row-subject (row)
  "Return subject string from Summary positional ROW."
  (aref row 7))

(defsubst nnus-summary-row-score (row)
  "Return numeric score from Summary positional ROW."
  (aref row 8))

(defsubst nnus-summary-row-mime-class (row)
  "Return 8-bit `mime_class' bitmask from Summary positional ROW."
  (if (> (length row) 9) (or (aref row 9) 0) 0))

(defsubst nnus-summary-row-bytes (row)
  "Return byte size column from Summary positional ROW, or 0."
  (if (> (length row) 10) (or (aref row 10) 0) 0))

(defsubst nnus-summary-row-xflags (row)
  "Return extended flags column from Summary positional ROW, or 0."
  (if (> (length row) 11) (or (aref row 11) 0) 0))

;;;; Gnus-Aligned Article Count Prompting

(defun nnus-summary-resolve-selection
    (group-name unread ticked total &optional all-arg ephemeral-p)
  "Determine `view.open' `:all' and `:last' selection for GROUP-NAME.
UNREAD, TICKED, and TOTAL are the local group counts.  ALL-ARG is
the raw prefix argument (nil, non-numeric `C-u', or integer `N'
where positive selects the N latest and negative selects the N
oldest).  EPHEMERAL-P selects `nnus-summary-large-ephemeral-threshold'.
Returns a plist `(:all BOOL :last INT-OR-NIL)' or nil if aborted."
  (cond
   ((integerp all-arg)
    (if (= all-arg 0)
        nil
      (list :all t :last all-arg)))
   (t
    (let* ((only-read-p
            (or (not (null all-arg))
                (and (<= (or unread 0) 0)
                     (<= (or ticked 0) 0))))
           (available
            (if only-read-p
                (or total 0)
              (+ (max 0 (or unread 0))
                 (max 0 (or ticked 0)))))
           (threshold
            (if ephemeral-p
                nnus-summary-large-ephemeral-threshold
              nnus-summary-large-group-threshold)))
      (if (and (integerp threshold)
               (> available threshold))
          (let* ((default-val (if only-read-p threshold available))
                 (prompt
                  (if only-read-p
                      (format-prompt
                       "How many articles from %s (available %d)"
                       default-val group-name available)
                    (format-prompt
                     "How many articles from %s"
                     default-val group-name)))
                 (input
                  (condition-case nil
                      (read-string
                       prompt nil nil
                       (number-to-string default-val))
                    (quit
                     (message "Quit getting the articles to read")
                     'quit))))
            (if (eq input 'quit)
                nil
              (let ((select
                     (if (string-match-p "\\`[ \t]*\\'" input)
                         default-val
                       (string-to-number input))))
                (cond
                 ((= select 0) nil)
                 ((>= (abs select) available)
                  (list :all only-read-p :last nil))
                 (t
                  (list :all only-read-p :last select))))))
        (list :all only-read-p :last nil))))))

;;;; Viewport Context, Banners, and Focus Overlay

(defun nnus-summary-effective-layout ()
  "Return active Summary layout symbol (`thread', `two-line', or `single-line')."
  (if (eq nnus-summary-layout-mode 'threaded)
      'thread
    (or nnus-summary-flat-style 'two-line)))

(defun nnus-summary-visible-count ()
  "Return logical article count rendered in the current viewport."
  (max 1 (length nnus-summary-rows)))

(defun nnus-summary-page-height ()
  "Return visual line height available for the Summary rows block."
  (let ((win (get-buffer-window (current-buffer) t))
        (chrome (if nnus-ui-use-header-line 0 2)))
    (if (window-live-p win)
        (max 4 (- (window-body-height win) chrome))
      20)))

(defun nnus-summary-active-banners ()
  "Return list of `(KIND . TEXT)' banners active in current buffer."
  (let ((st (nnus-summary-st))
        (out nil))
    (when (and nnus-summary-view (not (nnus-ipc-connected-p)))
      (push (cons 'error
                  "Connection to nnusd lost.  Press M-g to reconnect.")
            out))
    (let ((wf (or (nnus-summary-s-writeback-failed st) 0)))
      (when (> wf 0)
        (push
         (cons 'error
               (format
                "%d write-back operation%s failed or conflicted; inspect with nnusctl oplog list."
                wf (if (= wf 1) "" "s")))
         out)))
    (let ((parts nil))
      (when (and (nnus-summary-s-search-partial st)
                 (> (nnus-summary-s-search-unindexed st) 0))
        (push (format "Partial index: %d article(s) not yet indexed"
                      (nnus-summary-s-search-unindexed st))
              parts))
      (when (nnus-summary-s-search-truncated st)
        (push "Results capped at search limit" parts))
      (when (nnus-summary-s-search-like-fallback st)
        (push "Index rebuilding; using SQLite fallback search" parts))
      (when parts
        (push (cons 'warning (mapconcat #'identity (nreverse parts)
                                        " · "))
              out)))
    (when (and (stringp nnus-summary-status)
               (not (string-empty-p nnus-summary-status)))
      (push (cons (if (string-prefix-p "sync error:" nnus-summary-status)
                      'error
                    'warning)
                  nnus-summary-status)
            out))
    (nreverse out)))

(defun nnus-summary-empty-notice ()
  "Return `(TEXT . HINT)' empty-state notice for current buffer."
  (cond
   (nnus-summary-sync-job
    (cons "Syncing overviews in background…" nil))
   ((> nnus-summary-limit-depth 0)
    (cons "No articles match the active limit."
          "[/ w] widen · [M-g] rescan"))
   (nnus-summary-search-query
    (cons "No articles matched this search query."
          "[q] exit"))
   (t
    (cons "No articles in view."
          "[C-x C-s] reselect · [M-g] rescan"))))

(defun nnus-summary-core--row-cache-for (st width graphic-p gstyle)
  "Return per-buffer rendered-row cache in ST, clearing if inputs changed.
WIDTH, GRAPHIC-P, and GSTYLE form part of the viewport cache signature."
  (let* ((sig (list nnus-summary-snap width
                    (nnus-summary-effective-layout)
                    nnus-summary-slot-align
                    nnus-summary-entry-padding
                    nnus-summary-thread-inner-padding
                    nnus-summary-date-style
                    nnus-summary-date-format
                    nnus-summary-author-style
                    nnus-summary-thread-guide-style
                    nnus-summary-user-addresses
                    (nnus-summary-s-server-kind st)
                    (nnus-summary-s-group-kind st)
                    (nnus-summary-s-search-like-fallback st)
                    graphic-p gstyle))
         (cache (nnus-summary-s-row-cache st)))
    (unless (hash-table-p cache)
      (setq cache (make-hash-table :test 'equal :size 128))
      (setf (nnus-summary-s-row-cache st) cache))
    (unless (equal sig (nnus-summary-s-row-cache-sig st))
      (clrhash cache)
      (setf (nnus-summary-s-row-cache-sig st) sig))
    cache))

(defun nnus-summary-build-format-ctx (width)
  "Build pure formatting context plist for WIDTH."
  (let* ((st (nnus-summary-st))
         (win (get-buffer-window (current-buffer) t))
         (frame (and (window-live-p win) (window-frame win)))
         (graphic-p (display-graphic-p frame))
         (gstyle (nnus-render-effective-glyph-style frame)))
    (list :rows nnus-summary-rows
          :guides (nnus-summary-s-guides st)
          :origins nnus-summary-origins
          :thread-meta (nnus-summary-s-thread-meta st)
          :labels (nnus-summary-s-labels st)
          :recipients (nnus-summary-s-recipients st)
          :revisions (nnus-summary-s-revisions st)
          :updated (nnus-summary-s-updated st)
          :rsv (nnus-summary-s-rsv st)
          :start-index nnus-summary-start-index
          :width width
          :layout (nnus-summary-effective-layout)
          :slot-align nnus-summary-slot-align
          :entry-padding nnus-summary-entry-padding
          :inner-padding nnus-summary-thread-inner-padding
          :date-style nnus-summary-date-style
          :date-format nnus-summary-date-format
          :author-style nnus-summary-author-style
          :guide-style nnus-summary-thread-guide-style
          :user-addresses nnus-summary-user-addresses
          :active-aid nnus-summary-current-article
          :server-kind (nnus-summary-s-server-kind st)
          :group-kind (nnus-summary-s-group-kind st)
          :like-fallback (nnus-summary-s-search-like-fallback st)
          :banners (nnus-summary-active-banners)
          :empty-notice (nnus-summary-empty-notice)
          :graphic-p graphic-p
          :gstyle gstyle
          :row-cache (nnus-summary-core--row-cache-for
                      st width graphic-p gstyle))))

(defun nnus-summary-sync-current-overlay (&optional rel-idx)
  "Move reused focus overlays to interactive lines of REL-IDX.
Covers `[bol+1 .. eol-1]' so left and right `safe-gap' columns and
virtual Thread Head lines stay unshaded."
  (let* ((st (nnus-summary-st))
         (rw (nnus-summary-s-rows-widget st))
         (r-from (and rw (widget-get rw :from)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (spans (nnus-summary-s-row-spans st))
         (rel (or rel-idx
                  (and nnus-summary-anchor-index
                       (- nnus-summary-anchor-index
                          nnus-summary-start-index))))
         (span (and (vectorp spans) (integerp rel)
                    (>= rel 0) (< rel (length spans))
                    (aref spans rel)))
         (lines (and rbeg span (aref span 5)))
         (ovs (nnus-summary-s-current-overlays st))
         (used nil))
    (dolist (ln lines)
      (let* ((lbeg (+ rbeg (car ln)))
             (lend (+ rbeg (cdr ln)))
             (obeg (min (point-max) (1+ lbeg)))
             (oend (max obeg (min (point-max) (1- lend))))
             (ov (or (pop ovs)
                     (let ((o (make-overlay obeg oend nil t nil)))
                       (overlay-put o 'face 'nnus-summary-current)
                       (overlay-put o 'priority 10)
                       o))))
        (if (< obeg oend)
            (progn
              (move-overlay ov obeg oend (current-buffer))
              (overlay-put ov 'face 'nnus-summary-current)
              (push ov used))
          (delete-overlay ov)
          (push ov used))))
    (dolist (extra ovs)
      (delete-overlay extra)
      (push extra used))
    (setf (nnus-summary-s-current-overlays st) (nreverse used))))

(defun nnus-summary-header-limit-badge ()
  "Return the header badge string for active limits, or empty."
  (let ((lbl (nnus-summary-s-limit-label (nnus-summary-st))))
    (if (> nnus-summary-limit-depth 0)
        (if (and (stringp lbl) (not (string-empty-p lbl)))
            (format "  [limit %d: %s]"
                    nnus-summary-limit-depth lbl)
          (format "  [limit %d]" nnus-summary-limit-depth))
      "")))

(defun nnus-summary-header-badges ()
  "Return combined classic Summary header mode, search, and limit badges."
  (let ((st (nnus-summary-st)))
    (concat
     (if nnus-plugged "" "  [UNPLUGGED]")
     (if (and (stringp nnus-summary-search-query)
              (not (string-empty-p nnus-summary-search-query)))
         (format "  [search: %s]"
                 (nnus-render-fit-width nnus-summary-search-query 32 t))
       "")
     (if (and (nnus-summary-s-search-partial st)
              (> (nnus-summary-s-search-unindexed st) 0))
         (format "  [partial: %d unindexed]"
                 (nnus-summary-s-search-unindexed st))
       "")
     (if (nnus-summary-s-ephemeral st) "  [ephemeral]" "")
     (if (eq nnus-summary-layout-mode 'flat) "  [flat]" "")
     (if (and (stringp nnus-summary-sort-label)
              (not (string-empty-p nnus-summary-sort-label)))
         (format "  [sort: %s]" nnus-summary-sort-label)
       "")
     (nnus-summary-header-limit-badge))))

(defun nnus-summary-footer-string ()
  "Build the plain classic footer string showing current global position."
  (let* ((n (length nnus-summary-rows))
         (lo (if (> n 0) (1+ nnus-summary-start-index) 0))
         (hi (+ nnus-summary-start-index n))
         (proc (if (> nnus-summary-process-count 0)
                   (format "  #%d" nnus-summary-process-count)
                 ""))
         (lim (if (> nnus-summary-limit-depth 0)
                  (format "  lim:%d" nnus-summary-limit-depth)
                ""))
         (pos (if (> nnus-summary-total 0)
                  (format "%d-%d/%d (row %d)  snap %d%s%s"
                          lo hi nnus-summary-total
                          (1+ nnus-summary-anchor-index)
                          nnus-summary-snap proc lim)
                (format "0/0  snap %d%s%s"
                        nnus-summary-snap proc lim))))
    (format
     "%s   d/!/E/# mark  / limit  c catchup  M-n/M-p unread  q exit"
     pos)))

;;;; Optimistic Mark Algebra, Row Inspection, and Anchor Placement

(defun nnus-summary-mflags-for-op (mflags op)
  "Return updated MFLAGS after applying mark OP string."
  (let ((primary (logior nnus-mflag-ticked
                         nnus-mflag-dormant
                         nnus-mflag-expirable
                         nnus-mflag-killed)))
    (pcase op
      ("read"
       (logand mflags (lognot (logior nnus-mflag-unread
                                      primary))))
      ((or "unread" "clear")
       (logior (logand mflags (lognot primary))
               nnus-mflag-unread))
      ("tick"
       (logior (logand mflags (lognot primary))
               nnus-mflag-unread
               nnus-mflag-ticked))
      ("untick"
       (logand mflags (lognot nnus-mflag-ticked)))
      ("dormant"
       (logior (logand mflags (lognot primary))
               nnus-mflag-unread
               nnus-mflag-dormant))
      ("undormant"
       (logand mflags (lognot nnus-mflag-dormant)))
      ("expirable"
       (logior (logand mflags
                       (lognot (logior nnus-mflag-unread
                                       primary)))
               nnus-mflag-expirable))
      ("unexpirable"
       (logand mflags (lognot nnus-mflag-expirable)))
      ("killed"
       (logior (logand mflags
                       (lognot (logior nnus-mflag-unread
                                       primary)))
               nnus-mflag-killed))
      ("unkilled"
       (logand mflags (lognot nnus-mflag-killed)))
      ("replied" (logior mflags nnus-mflag-replied))
      ("unreplied"
       (logand mflags (lognot nnus-mflag-replied)))
      ("forwarded" (logior mflags nnus-mflag-forwarded))
      ("unforwarded"
       (logand mflags (lognot nnus-mflag-forwarded)))
      ("saved" (logior mflags nnus-mflag-saved))
      ("unsaved"
       (logand mflags (lognot nnus-mflag-saved)))
      ("seen" (logand mflags (lognot nnus-mflag-unseen)))
      ("unseen" (logior mflags nnus-mflag-unseen))
      ("downloadable"
       (logior mflags nnus-mflag-downloadable))
      ("undownloadable"
       (logand mflags (lognot nnus-mflag-downloadable)))
      (_ mflags))))

(defun nnus-summary-aid-at-point ()
  "Return the article ID on the current Summary line, or nil."
  (or (get-text-property (point) 'nnus-aid)
      (get-text-property (line-beginning-position) 'nnus-aid)))

(defun nnus-summary-index-at-point ()
  "Return the zero-based global snapshot index at point, or nil."
  (or (get-text-property (point) 'nnus-index)
      (get-text-property (line-beginning-position) 'nnus-index)))

(defun nnus-summary-first-row-pos ()
  "Return buffer position of the first rendered Summary row, or nil."
  (save-excursion
    (goto-char (point-min))
    (let ((pos (if (get-text-property (point) 'nnus-aid)
                   (point)
                 (next-single-property-change (point) 'nnus-aid))))
      (and pos (get-text-property pos 'nnus-aid) pos))))

(defun nnus-summary-goto-index (target-index)
  "Move point in the rendered Summary buffer to global TARGET-INDEX.
Lands directly on the interactive line content start via `row-spans'
and updates the reused focus overlay.  Returns non-nil on success."
  (let* ((st (nnus-summary-st))
         (n (length nnus-summary-rows))
         (start nnus-summary-start-index)
         (spans (nnus-summary-s-row-spans st))
         (rw (nnus-summary-s-rows-widget st))
         (r-from (and rw (widget-get rw :from)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from))))
    (when (and (> n 0)
               (>= target-index start)
               (< target-index (+ start n)))
      (let* ((rel (- target-index start))
             (sp (and (vectorp spans) (< rel (length spans))
                      (aref spans rel)))
             (dest (if (and rbeg sp)
                       (min (point-max) (+ rbeg (aref sp 2)))
                     (when-let* ((first (nnus-summary-first-row-pos)))
                       (save-excursion
                         (goto-char first)
                         (forward-line rel)
                         (line-beginning-position))))))
        (when dest
          (goto-char dest)
          (let ((aid (or (nnus-summary-aid-at-point)
                         (nnus-summary-row-aid
                          (aref nnus-summary-rows rel)))))
            (when aid
              (setq nnus-summary-anchor-aid aid
                    nnus-summary-anchor-index target-index))
            (nnus-summary-sync-current-overlay rel)
            (when-let* ((win (get-buffer-window (current-buffer) t)))
              (set-window-point win (point))
              (set-window-start win (point-min) t))
            t))))))

(defun nnus-summary-goto-aid-in-buffer (aid)
  "Move point in the rendered Summary buffer to AID, returning non-nil."
  (let ((n (length nnus-summary-rows))
        (found nil)
        (i 0))
    (while (and (< i n) (not found))
      (when (eql (nnus-summary-row-aid (aref nnus-summary-rows i))
                 aid)
        (setq found (+ nnus-summary-start-index i)))
      (setq i (1+ i)))
    (and found (nnus-summary-goto-index found))))

(defun nnus-summary-capture-anchor ()
  "Capture current Summary row anchor for coalesced refreshes."
  (or (nnus-summary-aid-at-point) nnus-summary-anchor-aid))

(defun nnus-summary-restore-anchor (anchor)
  "Restore Summary point to ANCHOR `aid' after `textui-refresh'."
  (buffer-disable-undo)
  (or (and anchor (nnus-summary-goto-aid-in-buffer anchor))
      (nnus-summary-goto-index nnus-summary-anchor-index)))

(defun nnus-summary-row-at-point ()
  "Return the rendered positional row vector at point, or nil."
  (let* ((idx (nnus-summary-index-at-point))
         (rel (and idx (- idx nnus-summary-start-index))))
    (when (and rel (>= rel 0) (< rel (length nnus-summary-rows)))
      (aref nnus-summary-rows rel))))

;;;; Low-Level View Lifecycle, Region Selection, and Metadata Queries

(defun nnus-summary-rpc-with-snap-retry (method params)
  "Call METHOD with PARAMS, auto-retrying once on `snap_expired'."
  (let ((req (copy-sequence params)))
    (condition-case err
        (car (nnus-ipc-call method req))
      (nnus-ipc-rpc-error
       (let ((code (nth 1 err))
             (data (nth 3 err)))
         (if (equal code "snap_expired")
             (let ((next-snap
                    (or (and (listp data)
                             (plist-get data :current_snap))
                        nnus-summary-snap-next)))
               (unless (integerp next-snap)
                 (signal (car err) (cdr err)))
               (setf nnus-summary-snap next-snap
                     nnus-summary-snap-next nil
                     nnus-summary-pending-new 0
                     (nnus-summary-s-window-cache (nnus-summary-st))
                     nil)
               (plist-put req :snap next-snap)
               (car (nnus-ipc-call method req)))
           (signal (car err) (cdr err))))))))

(defvar nnus-summary--pending-view-ops (make-hash-table :test 'eql)
  "Map of daemon view handle to count of in-flight async mutations.")

(defvar nnus-summary--deferred-view-close (make-hash-table :test 'eql)
  "Map of daemon view handle to deferred `view.close' `:merge_seen'.")

(defun nnus-summary-begin-view-op (vid)
  "Record an in-flight asynchronous mutation targeting daemon view VID."
  (when (integerp vid)
    (puthash vid
             (1+ (gethash vid nnus-summary--pending-view-ops 0))
             nnus-summary--pending-view-ops)))

(defun nnus-summary-end-view-op (vid)
  "Finish one async mutation on VID and run any deferred `view.close'."
  (when (integerp vid)
    (let ((left (1- (gethash vid nnus-summary--pending-view-ops 0))))
      (if (> left 0)
          (puthash vid left nnus-summary--pending-view-ops)
        (remhash vid nnus-summary--pending-view-ops)
        (let ((deferred (gethash vid nnus-summary--deferred-view-close
                                 'none)))
          (unless (eq deferred 'none)
            (remhash vid nnus-summary--deferred-view-close)
            (when (nnus-ipc-connected-p)
              (ignore-errors
                (nnus-ipc-call-async
                 "view.close"
                 (list :view vid :merge_seen deferred)
                 #'ignore #'ignore)))))))))

(defun nnus-summary-close-daemon-view (merge-seen)
  "Close the daemon view handle for the current buffer if still open.
When MERGE-SEEN is non-nil and view is not ephemeral, merge displayed
article numbers into `mark[seen]'.  If asynchronous mutations on this
view are still in flight, defers `view.close' until they complete."
  (let ((st (nnus-summary-st)))
    (when (and nnus-summary-view (not (nnus-summary-s-closed st)))
      (let ((vh nnus-summary-view)
            (do-merge (and merge-seen
                           (not (nnus-summary-s-ephemeral st)))))
        (setf (nnus-summary-s-closed st) t
              nnus-summary-view nil)
        (run-hook-with-args 'nnus-summary-active-group-functions nil)
        (if (> (gethash vh nnus-summary--pending-view-ops 0) 0)
            (puthash vh (if do-merge t :false)
                     nnus-summary--deferred-view-close)
          (when (nnus-ipc-connected-p)
            (ignore-errors
              (nnus-ipc-call
               "view.close"
               (list :view vh
                     :merge_seen (if do-merge t :false))))))))))

(defun nnus-summary-region-aids (beg end)
  "Return `[START-AID END-AID]' for Summary region BEG..END, or nil.
Safely narrows past standalone GUI padding lines without falling back
to unrelated rows outside `[BEG, END]'."
  (save-excursion
    (let* ((lo (min beg end))
           (hi (max beg end))
           (a1 (progn
                 (goto-char lo)
                 (or (nnus-summary-aid-at-point)
                     (let ((p (next-single-property-change
                               lo 'nnus-aid nil hi)))
                       (and p (< p hi)
                            (get-text-property p 'nnus-aid))))))
           (hi-pos (progn
                     (goto-char hi)
                     (when (and (> hi lo) (bolp))
                       (forward-char -1))
                     (point)))
           (a2 (or (get-text-property hi-pos 'nnus-aid)
                   (get-text-property (line-beginning-position)
                                      'nnus-aid)
                   (let ((p (previous-single-property-change
                             hi-pos 'nnus-aid nil lo)))
                     (and p (> p lo)
                          (get-text-property (1- p) 'nnus-aid))))))
      (when (and a1 a2)
        (vector a1 a2)))))

(defun nnus-summary-work-targets (arg)
  "Build `TargetsWire' plist for ARG following Gnus Process/Prefix."
  (let ((aid (nnus-summary-aid-at-point)))
    (cond
     (arg
      (unless aid
        (user-error "No article on current line"))
      (list :n (prefix-numeric-value arg) :current aid))
     ((use-region-p)
      (let ((reg (nnus-summary-region-aids
                  (region-beginning) (region-end))))
        (unless reg
          (user-error "No articles in region"))
        (list :region reg)))
     (t
      (let ((t-pl (list :process t)))
        (when aid
          (setq t-pl (plist-put t-pl :current aid)))
        t-pl)))))

(defun nnus-summary-async-view-op-p ()
  "Return non-nil when heavy view operations should run asynchronously."
  (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                 (nnus-ipc-should-wait-p t nil)))
       (> nnus-summary-total nnus-summary-async-view-threshold)))

(defun nnus-summary-current-gid (&optional buffer)
  "Return active group ID of Summary BUFFER (default `*nnus-summary*')."
  (let ((buf (or buffer (get-buffer nnus-summary-buffer-name))))
    (and (buffer-live-p buf)
         (buffer-local-value 'nnus-summary-gid buf))))

(defun nnus-summary-current-view ()
  "Return the active daemon view handle in the current Summary buffer."
  nnus-summary-view)

(defun nnus-summary-current-mflags ()
  "Return the wire mark bitmask of the Summary row at point, or nil."
  (when-let* ((row (nnus-summary-row-at-point)))
    (nnus-summary-row-mflags row)))

(defun nnus-summary-search-info ()
  "Return active search view metadata plist for `*nnus-summary*'."
  (list :query nnus-summary-search-query
        :scope (nnus-summary-s-search-scope (nnus-summary-st))
        :group-name nnus-summary-group-name))

(defun nnus-summary-origin-at-point ()
  "Return `(AID ORIGIN-GID ORIGIN-NAME ORIGIN-NUM)' for point, or nil."
  (let* ((aid (nnus-summary-aid-at-point))
         (idx (nnus-summary-index-at-point))
         (rel (and idx (- idx nnus-summary-start-index)))
         (orig (and rel
                    (vectorp nnus-summary-origins)
                    (>= rel 0)
                    (< rel (length nnus-summary-origins))
                    (aref nnus-summary-origins rel))))
    (when (and aid orig (vectorp orig) (>= (length orig) 3))
      (list aid (aref orig 0) (aref orig 1) (aref orig 2)))))

(defun nnus-summary-shift-span (sp delta)
  "Return copy of Summary span vector SP with offsets shifted by DELTA."
  (let ((lines nil))
    (dolist (ln (aref sp 5))
      (push (cons (+ (car ln) delta) (+ (cdr ln) delta)) lines))
    (vector (+ (aref sp 0) delta)
            (+ (aref sp 1) delta)
            (+ (aref sp 2) delta)
            (aref sp 3)
            (aref sp 4)
            (nreverse lines))))

(defun nnus-summary-scroll-overlap-p (old-rows new-rows delta keep)
  "Return non-nil if KEEP rows match between OLD-ROWS+DELTA and NEW-ROWS."
  (let ((i 0)
        (ok t))
    (while (and ok (< i keep))
      (let ((a (aref old-rows (+ delta i)))
            (b (aref new-rows i)))
        (unless (and (eql (aref a 0) (aref b 0))
                     (eql (aref a 1) (aref b 1))
                     (eql (aref a 2) (aref b 2))
                     (eql (aref a 3) (aref b 3)))
          (setq ok nil)))
      (setq i (1+ i)))
    ok))

(defun nnus-summary-subseq-opt (vec beg end)
  "Return sub-vector `[BEG, END)' of VEC when VEC is long enough."
  (when (and (vectorp vec) (>= (length vec) end))
    (cl-subseq vec beg end)))

(defun nnus-summary-cache-put (slice &optional limit)
  "Insert SLICE plist into the MRU window cache keeping LIMIT entries."
  (let ((snap (plist-get slice :snap))
        (cap (or limit 3)))
    (setf (nnus-summary-s-window-cache (nnus-summary-st))
          (cons slice
                (seq-take
                 (seq-filter
                  (lambda (c) (eql (plist-get c :snap) snap))
                  (nnus-summary-s-window-cache (nnus-summary-st)))
                 (1- cap))))))

(defun nnus-summary-cache-find (snap start end &optional must-idx)
  "Return a cached slice for SNAP covering `[START, END)' and MUST-IDX."
  (seq-find
   (lambda (c)
     (and (eql (plist-get c :snap) snap)
          (<= (plist-get c :start) start)
          (>= (plist-get c :end) end)
          (or (null must-idx)
              (and (<= (plist-get c :start) must-idx)
                   (< must-idx (plist-get c :end))))))
   (nnus-summary-s-window-cache (nnus-summary-st))))

(provide 'nnus-summary-core)
;;; nnus-summary-core.el ends here
