;;; nnus-summary-core.el --- Summary state, viewport, and cache -*- lexical-binding: t; -*-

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

;; Core buffer state, multi-line virtual viewport packing, current-row
;; overlay focus, sticky two-zone `header-line-format', 3-window
;; prefetch cache, and shared view/mark RPC primitives for
;; `*nnus-summary*'.
;;
;; Delegates pure row, banner, and header-line formatting to
;; `nnus-summary-format' and shared glyph/alignment primitives to
;; `nnus-render', keeping zero circular `require's, zero cross-file
;; `--' accesses, and zero `string-pixel-width' calls on the scroll
;; hot path.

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
(require 'textui)
(require 'wid-edit)

(declare-function nnus-summary-save-article-mail "nnus-summary-ops"
                  (&optional arg))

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

(defcustom nnus-summary-default-saver #'nnus-summary-save-article-mail
  "Default article saver function called by `o' and `O o'.
Defaults to `nnus-summary-save-article-mail' (Unix mbox format)."
  :type '(choice (function-item :tag "Unix mbox file"
                                nnus-summary-save-article-mail)
                 (function-item :tag "Append raw RFC 5322 file"
                                nnus-summary-save-article-file)
                 (function-item :tag "Overwrite raw RFC 5322 file"
                                nnus-summary-write-article-file)
                 (function-item :tag "Append body file"
                                nnus-summary-save-article-body-file)
                 (function-item :tag "Overwrite body file"
                                nnus-summary-write-article-body-file)
                 function)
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

(defvar nnus-summary--cache-limit 3
  "Maximum number of prefetched window slices cached per buffer.")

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

;;;; Viewport Context, Banners, and Overlay Focus Management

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

(defun nnus-summary-core--active-banners ()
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

(defun nnus-summary-core--empty-notice ()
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

(defun nnus-summary-core--build-format-ctx (width)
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
          :banners (nnus-summary-core--active-banners)
          :empty-notice (nnus-summary-core--empty-notice)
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

;;;; TextUI Custom Block Widgets (`define-widget')

(defun nnus-summary-core--rows-layout (widget width)
  "Build plain text and render metadata for WIDGET within WIDTH cols."
  (let* ((st (nnus-summary-st))
         (w (max 36 (or width 80)))
         (ctx (nnus-summary-core--build-format-ctx w))
         (rendered (nnus-summary-format-viewport ctx)))
    (ignore widget)
    (setf (nnus-summary-s-pending-render st) rendered
          (nnus-summary-s-row-spans st) (plist-get rendered :row-spans)
          (nnus-summary-s-leading-w st) (plist-get rendered :leading-w)
          (nnus-summary-s-banner-lines st)
          (or (plist-get rendered :banner-lines) 0))
    (plist-get rendered :text)))

(defun nnus-summary-core--paint-rows (widget from to)
  "Install propertized Summary rows into FROM..TO for WIDGET."
  (let* ((inhibit-read-only t)
         (inhibit-modification-hooks t)
         (buffer-undo-list t)
         (st (nnus-summary-st))
         (rendered (nnus-summary-s-pending-render st)))
    (when rendered
      (let ((ptext (plist-get rendered :text)))
        (save-excursion
          (delete-region from to)
          (goto-char from)
          (insert ptext)
          (when widget
            (set-marker (widget-get widget :from) from)
            (set-marker (widget-get widget :to) (point)))))
      (setf (nnus-summary-s-pending-render st) nil))))

(defun nnus-summary-core--rows-attach (widget from to)
  "Attach `nnus-summary-rows' WIDGET to FROM..TO and paint properties."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-rows-widget (nnus-summary-st)) widget)
  (nnus-summary-core--paint-rows widget from to)
  (nnus-summary-sync-current-overlay))

(define-widget 'nnus-summary-rows 'default
  "Top-level block widget rendering `*nnus-summary*' rows."
  :textui-layout #'nnus-summary-core--rows-layout
  :textui-attach #'nnus-summary-core--rows-attach)

;;;; Sticky Two-Zone `header-line-format' and Classic Block Fallback

(defun nnus-summary-render-header-line ()
  "Return propertized two-zone sticky `header-line-format' string."
  (let* ((st (nnus-summary-st))
         (spec
          (nnus-summary-format-header-spec
           (list :server-kind (nnus-summary-s-server-kind st)
                 :group-kind (nnus-summary-s-group-kind st)
                 :group-name nnus-summary-group-name
                 :search-query nnus-summary-search-query
                 :closed (nnus-summary-s-closed st)
                 :plugged nnus-plugged
                 :syncing (or nnus-summary-sync-job
                              nnus-summary-refer-pending)
                 :last-sync (nnus-summary-s-last-sync st)
                 :writeback-failed (nnus-summary-s-writeback-failed st)
                 :writeback-pending
                 (nnus-summary-s-writeback-pending st)
                 :search-partial (nnus-summary-s-search-partial st)
                 :search-unindexed (nnus-summary-s-search-unindexed st)
                 :limit-depth nnus-summary-limit-depth
                 :limit-label (nnus-summary-s-limit-label st)
                 :pending-new nnus-summary-pending-new
                 :process-count nnus-summary-process-count
                 :symbolic-arg nnus-summary-symbolic-arg
                 :read-only (nnus-summary-s-read-only st)
                 :ephemeral (nnus-summary-s-ephemeral st)
                 :layout-mode nnus-summary-layout-mode
                 :sort-label nnus-summary-sort-label
                 :unread nnus-summary-unread
                 :total nnus-summary-total))))
    (nnus-render-header-line-zones spec (window-body-width))))

(defun nnus-summary-sync-header-line ()
  "Sync buffer-local `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-summary-render-header-line)))))

(defun nnus-summary-core--header-layout (widget width)
  "Lay out classic Summary header line for WIDGET at WIDTH."
  (let* ((title (widget-get widget :title))
         (eph (widget-get widget :ephemeral))
         (pend (widget-get widget :pending))
         (stat (widget-get widget :status))
         (text (concat title eph pend stat)))
    (concat (nnus-render-fit-width text (max 24 (1- width)) t)
            "\n")))

(defun nnus-summary-core--paint-header (widget from to)
  "Apply classic Summary header semantic faces for WIDGET on FROM..TO."
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (title-len (length (or (widget-get widget :title) "")))
         (eph-len (length (or (widget-get widget :ephemeral) "")))
         (pend-len (length (or (widget-get widget :pending) "")))
         (end (max from (1- to)))
         (p-title (min end (+ from title-len)))
         (p-eph (min end (+ p-title eph-len)))
         (p-pend (min end (+ p-eph pend-len))))
    (add-text-properties from to '(read-only t front-sticky t))
    (put-text-property from p-title 'face 'nnus-header)
    (when (< p-title p-eph)
      (put-text-property p-title p-eph 'face 'nnus-header-status))
    (when (< p-eph p-pend)
      (put-text-property p-eph p-pend 'face 'nnus-summary-pending))
    (when (< p-pend end)
      (put-text-property p-pend end 'face 'nnus-header-status))))

(defun nnus-summary-core--header-attach (widget from to)
  "Attach classic Summary header WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-header-widget (nnus-summary-st)) widget)
  (nnus-summary-core--paint-header widget from to))

(define-widget 'nnus-summary-header 'default
  "Zero-pixel-measure single-line classic header block widget."
  :textui-layout #'nnus-summary-core--header-layout
  :textui-attach #'nnus-summary-core--header-attach)

(defun nnus-summary-core--footer-layout (widget width)
  "Lay out classic Summary footer line for WIDGET at WIDTH."
  (concat (nnus-render-fit-width
           (or (widget-get widget :text) "")
           (max 24 (1- width)) t)
          "\n"))

(defun nnus-summary-core--footer-attach (widget from to)
  "Attach classic Summary footer WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-footer-widget (nnus-summary-st)) widget)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (set-text-properties
     from to '(face nnus-header-status read-only t front-sticky t))))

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

(defun nnus-summary-refresh-viewport-in-place ()
  "Update rows (and classic footer when active) in place at same width.
Returns non-nil if the fast path succeeded; nil requests full refresh."
  (let* ((st (nnus-summary-st))
         (rw (nnus-summary-s-rows-widget st))
         (fw (unless nnus-ui-use-header-line
               (nnus-summary-s-footer-widget st)))
         (win (get-buffer-window (current-buffer) t))
         (w (and (window-live-p win)
                 (max 0 (1- (window-body-width win)))))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (rend-old (and (markerp r-to)
                        (eq (marker-buffer r-to) (current-buffer))
                        (marker-position r-to))))
    (cond
     ((and nnus-ui-use-header-line
           w (boundp 'textui--last-width) (eql w textui--last-width)
           rbeg rend-old
           (<= (point-min) rbeg) (<= rbeg rend-old)
           (<= rend-old (point-max)))
      (let* ((inhibit-read-only t)
             (inhibit-modification-hooks t)
             (buffer-undo-list t)
             (rows-text (nnus-summary-core--rows-layout rw w)))
        (delete-region rbeg rend-old)
        (goto-char rbeg)
        (insert rows-text)
        (let ((rend (point)))
          (set-marker r-from rbeg)
          (set-marker r-to rend)
          (setf (nnus-summary-s-pending-render st) nil)))
      (nnus-summary-sync-current-overlay)
      (buffer-disable-undo)
      t)
     ((not nnus-ui-use-header-line)
      (let* ((f-from (and fw (widget-get fw :from)))
             (f-to (and fw (widget-get fw :to)))
             (fbeg-old (and (markerp f-from)
                            (eq (marker-buffer f-from) (current-buffer))
                            (marker-position f-from)))
             (fend-old (and (markerp f-to)
                            (eq (marker-buffer f-to) (current-buffer))
                            (marker-position f-to))))
        (when (and w
                   (boundp 'textui--last-width)
                   (eql w textui--last-width)
                   rbeg rend-old fbeg-old fend-old
                   (<= (point-min) rbeg)
                   (<= rbeg rend-old)
                   (<= rend-old fbeg-old)
                   (<= fbeg-old fend-old)
                   (<= fend-old (point-max)))
          (widget-put fw :text (nnus-summary-footer-string))
          (let* ((inhibit-read-only t)
                 (inhibit-modification-hooks t)
                 (buffer-undo-list t)
                 (rows-text (nnus-summary-core--rows-layout rw w))
                 (foot-text (nnus-summary-core--footer-layout fw w))
                 (sep (if (> fbeg-old rend-old)
                          (buffer-substring rend-old fbeg-old)
                        "")))
            (delete-region rbeg fend-old)
            (goto-char rbeg)
            (insert rows-text)
            (let ((rend (point)))
              (when (> (length sep) 0)
                (insert sep))
              (let ((fbeg (point)))
                (insert foot-text)
                (let ((fend (point)))
                  (set-marker r-from rbeg)
                  (set-marker r-to rend)
                  (set-marker f-from fbeg)
                  (set-marker f-to fend)
                  (setf (nnus-summary-s-pending-render st) nil)
                  (set-text-properties
                   fbeg fend
                   '(face nnus-header-status
                          read-only t front-sticky t))))))
          (nnus-summary-sync-current-overlay)
          (buffer-disable-undo)
          t))))))

(defun nnus-summary-refresh-buffer (&optional buffer)
  "Refresh BUFFER with `textui-refresh' while keeping undo disabled."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (buffer-disable-undo)
        (textui-refresh buf)
        (buffer-disable-undo)
        (when nnus-ui-use-header-line
          (force-mode-line-update))))))

;;;; Single-Row Optimistic In-Place Repaint (<= 2 ms Hot Path)

(defun nnus-summary-core--shift-span (sp delta)
  "Return copy of span vector SP with offsets shifted by DELTA."
  (vector (+ (aref sp 0) delta)
          (+ (aref sp 1) delta)
          (+ (aref sp 2) delta)
          (aref sp 3)
          (aref sp 4)
          (mapcar (lambda (ln)
                    (cons (+ (car ln) delta) (+ (cdr ln) delta)))
                  (aref sp 5))))

(defun nnus-summary-repaint-row (rel-idx)
  "Repaint only logical row REL-IDX in place using cached `row-spans'.
Shifts subsequent relative span offsets and widget markers when the
replacement length changes.  Returns non-nil on success."
  (let* ((st (nnus-summary-st))
         (rw (nnus-summary-s-rows-widget st))
         (fw (unless nnus-ui-use-header-line
               (nnus-summary-s-footer-widget st)))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (spans (nnus-summary-s-row-spans st))
         (n (length nnus-summary-rows)))
    (when (and rbeg (vectorp spans) (= (length spans) n)
               (>= rel-idx 0) (< rel-idx n))
      (let* ((old-sp (aref spans rel-idx))
             (p0 (+ rbeg (aref old-sp 0)))
             (p1 (+ rbeg (aref old-sp 1)))
             (win (get-buffer-window (current-buffer) t))
             (w (if (window-live-p win)
                    (max 36 (1- (window-body-width win)))
                  80))
             (ctx (nnus-summary-core--build-format-ctx w))
             (res (nnus-summary-format-single-row
                   ctx rel-idx (nnus-summary-s-leading-w st)))
             (text (plist-get res :text))
             (new-sp (plist-get res :span))
             (delta (- (length text) (- p1 p0))))
        (when (and (<= (point-min) p0) (<= p0 p1) (<= p1 (point-max)))
          (let ((pt-in-row (and (>= (point) p0) (< (point) p1))))
            (save-excursion
              (let ((inhibit-read-only t)
                    (inhibit-modification-hooks t)
                    (buffer-undo-list t)
                    (old-end (and (markerp r-to) (marker-position r-to)))
                    (f-from (and fw (widget-get fw :from)))
                    (f-to (and fw (widget-get fw :to)))
                    (fbeg-old (and fw (markerp (widget-get fw :from))
                                   (marker-position
                                    (widget-get fw :from))))
                    (fend-old (and fw (markerp (widget-get fw :to))
                                   (marker-position
                                    (widget-get fw :to)))))
                (delete-region p0 p1)
                (goto-char p0)
                (insert text)
                (aset spans rel-idx
                      (nnus-summary-core--shift-span
                       new-sp (aref old-sp 0)))
                (when (/= delta 0)
                  (let ((j (1+ rel-idx)))
                    (while (< j n)
                      (aset spans j
                            (nnus-summary-core--shift-span
                             (aref spans j) delta))
                      (setq j (1+ j))))
                  (when old-end
                    (set-marker r-to (+ old-end delta)))
                  (when (and f-from fbeg-old)
                    (set-marker f-from (+ fbeg-old delta)))
                  (when (and f-to fend-old)
                    (set-marker f-to (+ fend-old delta))))))
            (when pt-in-row
              (let ((dest (min (point-max)
                               (+ rbeg (aref (aref spans rel-idx) 2)))))
                (goto-char dest)
                (when (window-live-p win)
                  (set-window-point win dest)))))
          (nnus-summary-sync-current-overlay)
          t)))))

(defun nnus-summary-header-limit-badge ()
  "Return the header badge string for active limits, or empty."
  (let ((lbl (nnus-summary-s-limit-label (nnus-summary-st))))
    (if (> nnus-summary-limit-depth 0)
        (if (and (stringp lbl) (not (string-empty-p lbl)))
            (format "  [limit %d: %s]"
                    nnus-summary-limit-depth lbl)
          (format "  [limit %d]" nnus-summary-limit-depth))
      "")))

(defun nnus-summary-core--header-badges ()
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

(defun nnus-summary-repaint-header ()
  "Repaint the Summary header in place after unread or status changes."
  (if nnus-ui-use-header-line
      (progn
        (nnus-summary-sync-header-line)
        (force-mode-line-update)
        t)
    (let* ((st (nnus-summary-st))
           (hw (nnus-summary-s-header-widget st))
           (rw (nnus-summary-s-rows-widget st))
           (fw (nnus-summary-s-footer-widget st))
           (win (get-buffer-window (current-buffer) t))
           (w (and (window-live-p win)
                   (max 0 (1- (window-body-width win)))))
           (h-from (and hw (widget-get hw :from)))
           (h-to (and hw (widget-get hw :to)))
           (r-from (and rw (widget-get rw :from)))
           (r-to (and rw (widget-get rw :to)))
           (f-from (and fw (widget-get fw :from)))
           (f-to (and fw (widget-get fw :to)))
           (hbeg (and (markerp h-from)
                      (eq (marker-buffer h-from) (current-buffer))
                      (marker-position h-from)))
           (hend-old (and (markerp h-to)
                          (eq (marker-buffer h-to) (current-buffer))
                          (marker-position h-to)))
           (rbeg-old (and (markerp r-from)
                          (eq (marker-buffer r-from) (current-buffer))
                          (marker-position r-from)))
           (rend-old (and (markerp r-to)
                          (eq (marker-buffer r-to) (current-buffer))
                          (marker-position r-to)))
           (fbeg-old (and (markerp f-from)
                          (eq (marker-buffer f-from) (current-buffer))
                          (marker-position f-from)))
           (fend-old (and (markerp f-to)
                          (eq (marker-buffer f-to) (current-buffer))
                          (marker-position f-to))))
      (when (and w hbeg hend-old rbeg-old rend-old fbeg-old fend-old
                 (<= (point-min) hbeg)
                 (<= hbeg hend-old)
                 (<= hend-old rbeg-old)
                 (<= rbeg-old rend-old)
                 (<= rend-old fbeg-old)
                 (<= fbeg-old fend-old)
                 (<= fend-old (point-max)))
        (let* ((title (format "%s  [%s  %d/%d unread]"
                              nnus-summary-group-name
                              (nnus-summary-s-server-name st)
                              nnus-summary-unread
                              nnus-summary-total))
               (eph (nnus-summary-core--header-badges))
               (pend (if (> nnus-summary-pending-new 0)
                         (format "  +%d new (M-g)"
                                 nnus-summary-pending-new)
                       ""))
               (stat (if (and nnus-summary-status
                              (not (string-empty-p
                                    nnus-summary-status)))
                         (format "  %s" nnus-summary-status)
                       "")))
          (widget-put hw :title title)
          (widget-put hw :ephemeral eph)
          (widget-put hw :pending pend)
          (widget-put hw :status stat)
          (let* ((inhibit-read-only t)
                 (inhibit-modification-hooks t)
                 (buffer-undo-list t)
                 (old-pt (point))
                 (new-text (nnus-summary-core--header-layout hw w))
                 (old-text (buffer-substring-no-properties
                            hbeg hend-old)))
            (unless (equal new-text old-text)
              (delete-region hbeg hend-old)
              (goto-char hbeg)
              (insert new-text)
              (let* ((hend-new (point))
                     (delta (- hend-new hend-old)))
                (set-marker h-from hbeg)
                (set-marker h-to hend-new)
                (set-marker r-from (+ rbeg-old delta))
                (set-marker r-to (+ rend-old delta))
                (set-marker f-from (+ fbeg-old delta))
                (set-marker f-to (+ fend-old delta))
                (nnus-summary-core--paint-header hw hbeg hend-new)
                (goto-char
                 (if (>= old-pt hend-old)
                     (+ old-pt delta)
                   (min old-pt hend-new)))
                (set-window-point win (point))
                (nnus-summary-sync-current-overlay))))
          t)))))

(defun nnus-summary-repaint-footer ()
  "Repaint the Summary footer (or sticky header-line) in place."
  (if nnus-ui-use-header-line
      (progn
        (force-mode-line-update)
        t)
    (let* ((fw (nnus-summary-s-footer-widget (nnus-summary-st)))
           (win (get-buffer-window (current-buffer) t))
           (w (and (window-live-p win)
                   (max 0 (1- (window-body-width win)))))
           (f-from (and fw (widget-get fw :from)))
           (f-to (and fw (widget-get fw :to)))
           (fbeg (and (markerp f-from)
                      (eq (marker-buffer f-from) (current-buffer))
                      (marker-position f-from)))
           (fend (and (markerp f-to)
                      (eq (marker-buffer f-to) (current-buffer))
                      (marker-position f-to))))
      (when (and w fbeg fend (<= (point-min) fbeg)
                 (<= fbeg fend) (<= fend (point-max)))
        (widget-put fw :text (nnus-summary-footer-string))
        (let* ((inhibit-read-only t)
               (inhibit-modification-hooks t)
               (buffer-undo-list t)
               (new-text (nnus-summary-core--footer-layout fw w))
               (old-text (buffer-substring-no-properties fbeg fend)))
          (unless (equal new-text old-text)
            (save-excursion
              (delete-region fbeg fend)
              (goto-char fbeg)
              (insert new-text)
              (let ((fend-new (point)))
                (set-marker f-from fbeg)
                (set-marker f-to fend-new)
                (set-text-properties
                 fbeg fend-new
                 '(face nnus-header-status
                        read-only t front-sticky t))))))
        t))))

(define-widget 'nnus-summary-footer 'default
  "Zero-pixel-measure single-line classic footer block widget."
  :textui-layout #'nnus-summary-core--footer-layout
  :textui-attach #'nnus-summary-core--footer-attach)

(defun nnus-summary-render (_state)
  "Render `*nnus-summary*' as a TextUI block-only frame list."
  (nnus-summary-sync-header-line)
  (let* ((st (nnus-summary-st))
         (rows-block
          (list :type 'nnus-summary-rows
                :rows nnus-summary-rows
                :guides (nnus-summary-s-guides st)
                :start-index nnus-summary-start-index
                :syncing (and nnus-summary-sync-job t))))
    (if nnus-ui-use-header-line
        (progn
          (setf (nnus-summary-s-header-widget st) nil
                (nnus-summary-s-footer-widget st) nil)
          (list rows-block))
      (let* ((title (format "%s  [%s  %d/%d unread]"
                            nnus-summary-group-name
                            (nnus-summary-s-server-name st)
                            nnus-summary-unread
                            nnus-summary-total))
             (eph (nnus-summary-core--header-badges))
             (pend (if (> nnus-summary-pending-new 0)
                       (format "  +%d new (M-g)"
                               nnus-summary-pending-new)
                     ""))
             (stat (if (and nnus-summary-status
                            (not (string-empty-p
                                  nnus-summary-status)))
                       (format "  %s" nnus-summary-status)
                     ""))
             (footer (nnus-summary-footer-string)))
        (list
         (list :type 'nnus-summary-header
               :title title
               :ephemeral eph
               :pending pend
               :status stat)
         rows-block
         (list :type 'nnus-summary-footer
               :text footer))))))

;;;; Optimistic Local Mark & Active-Article Updates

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

(defun nnus-summary-core--find-visible-root (rows rel-idx)
  "Return index of the owning `depth == 0' root for REL-IDX in ROWS."
  (let ((i rel-idx))
    (while (and (> i 0) (> (aref (aref rows i) 1) 0))
      (setq i (1- i)))
    (and (>= i 0) (= (aref (aref rows i) 1) 0) i)))

(defun nnus-summary-core--adjust-thread-meta
    (tmeta rows rel-idx old-mf new-mf)
  "Adjust cached TMETA entry for owning root of REL-IDX in ROWS.
Returns the owning root index if modified, or nil."
  (when (and (vectorp tmeta) (= (length tmeta) (length rows)))
    (let* ((old-u (if (/= (logand old-mf nnus-mflag-unread) 0) 1 0))
           (new-u (if (/= (logand new-mf nnus-mflag-unread) 0) 1 0))
           (old-t (if (/= (logand old-mf nnus-mflag-ticked) 0) 1 0))
           (new-t (if (/= (logand new-mf nnus-mflag-ticked) 0) 1 0))
           (du (- new-u old-u)))
      (when (or (/= du 0) (/= old-t new-t))
        (when-let* ((root-i
                     (nnus-summary-core--find-visible-root
                      rows rel-idx))
                    (entry (aref tmeta root-i)))
          (when (vectorp entry)
            (let ((next-u (max 0 (+ (aref entry 0) du)))
                  (next-t (if (> new-t 0)
                              1
                            (if (and (= old-t 1) (= new-t 0))
                                (let ((j root-i)
                                      (any 0)
                                      (n (length rows)))
                                  (while (and (< j n)
                                              (or (= j root-i)
                                                  (> (aref (aref rows j)
                                                           1)
                                                     0)))
                                    (when (/= (logand
                                               (aref (aref rows j) 3)
                                               nnus-mflag-ticked)
                                              0)
                                      (setq any 1))
                                    (setq j (1+ j)))
                                  any)
                              (aref entry 2)))))
              (aset tmeta root-i (vector next-u (aref entry 1) next-t))
              root-i)))))))

(defun nnus-summary-apply-local-mflags (aids fn)
  "Apply FN to `mflags' of rows matching AIDS and repaint visible rows.
AIDS is a vector or list of `aid' integers, or `all' for every row.
Updates owning Thread Head counts when unread or ticked marks change."
  (let* ((st (nnus-summary-st))
         (aid-table
          (unless (eq aids 'all)
            (let ((ht (make-hash-table :test 'eql)))
              (seq-doseq (a aids)
                (puthash a t ht))
              ht)))
         (threaded-p (eq (nnus-summary-effective-layout) 'thread))
         (dirty-rels nil))
    ;; Update cached slices and their `thread_meta' counters.
    (dolist (slice (nnus-summary-s-window-cache st))
      (let ((srows (plist-get slice :rows))
            (stmeta (plist-get slice :thread-meta)))
        (dotimes (i (length srows))
          (let* ((r (aref srows i))
                 (a (nnus-summary-row-aid r)))
            (when (or (eq aids 'all) (gethash a aid-table))
              (let* ((old-mf (aref r 3))
                     (new-mf (funcall fn old-mf)))
                (aset r 3 new-mf)
                (when threaded-p
                  (nnus-summary-core--adjust-thread-meta
                   stmeta srows i old-mf new-mf))))))))
    ;; Update currently rendered rows and collect dirty indices.
    (let ((vtmeta (nnus-summary-s-thread-meta st)))
      (dotimes (i (length nnus-summary-rows))
        (let* ((r (aref nnus-summary-rows i))
               (a (nnus-summary-row-aid r)))
          (when (or (eq aids 'all) (gethash a aid-table))
            (let* ((old-mf (aref r 3))
                   (new-mf (funcall fn old-mf)))
              (aset r 3 new-mf)
              (cl-pushnew i dirty-rels)
              (when threaded-p
                (when-let* ((root-i
                             (nnus-summary-core--adjust-thread-meta
                              vtmeta nnus-summary-rows i
                              old-mf new-mf)))
                  (cl-pushnew root-i dirty-rels))
                (when (null vtmeta)
                  (when-let* ((root-i
                               (nnus-summary-core--find-visible-root
                                nnus-summary-rows i)))
                    (cl-pushnew root-i dirty-rels)))))))))
    (cond
     ((null dirty-rels) nil)
     ((<= (length dirty-rels) 8)
      (let ((ok t))
        (dolist (rel (sort dirty-rels #'<))
          (unless (nnus-summary-repaint-row rel)
            (setq ok nil)))
        (unless ok
          (unless (nnus-summary-refresh-viewport-in-place)
            (nnus-summary-refresh-buffer (current-buffer))))))
     (t
      (unless (nnus-summary-refresh-viewport-in-place)
        (nnus-summary-refresh-buffer (current-buffer)))
      (nnus-summary-goto-index nnus-summary-anchor-index)))))

(defun nnus-summary-set-active-article (aid &optional no-history)
  "Set the active reading article to AID and repaint old and new rows.
When NO-HISTORY is nil, push the previous active article onto history."
  (let ((old nnus-summary-current-article))
    (unless no-history
      (when (and old (not (eql old aid)))
        (let ((st (nnus-summary-st)))
          (push old (nnus-summary-s-article-history st))
          (when (> (length (nnus-summary-s-article-history st)) 256)
            (setcdr (nthcdr 255 (nnus-summary-s-article-history st))
                    nil)))))
    (setq nnus-summary-current-article aid)
    (unless (eql old aid)
      (dotimes (i (length nnus-summary-rows))
        (let ((row-aid (nnus-summary-row-aid (aref nnus-summary-rows i))))
          (when (or (eql row-aid old) (eql row-aid aid))
            (nnus-summary-repaint-row i)))))))

(defun nnus-summary-refresh-visible ()
  "Clear local window cache and redraw current viewport from `nnusd'."
  (let ((st (nnus-summary-st)))
    (setf (nnus-summary-s-window-cache st) nil
          (nnus-summary-s-row-cache-sig st) nil))
  (when (> nnus-summary-total 0)
    (let* ((page-h (nnus-summary-page-height))
           (screen-row (max 0 (- nnus-summary-anchor-index
                                 nnus-summary-start-index)))
           (slice
            (if nnus-summary-anchor-aid
                (nnus-summary-fetch-and-cache
                 :anchor nnus-summary-anchor-aid
                 :prev-index nnus-summary-anchor-index
                 :before page-h
                 :after (* 2 page-h))
              (nnus-summary-fetch-and-cache
               :at "first"
               :before 0
               :after (* 2 page-h))))
           (idx (plist-get slice :index)))
      (nnus-summary-apply-slice
       slice (max 0 (- idx screen-row)) page-h idx))))

;;;; Row Inspection and Logical Point Placement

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

;;;; 3-Window Local Prefetch Cache & Anchor-Centric Viewport Packing

(defun nnus-summary--cache-put (slice)
  "Insert SLICE plist into the 3-entry MRU local window cache."
  (let ((snap (plist-get slice :snap)))
    (setf (nnus-summary-s-window-cache (nnus-summary-st))
          (cons slice
                (seq-take
                 (seq-filter
                  (lambda (c) (eql (plist-get c :snap) snap))
                  (nnus-summary-s-window-cache (nnus-summary-st)))
                 (1- nnus-summary--cache-limit))))))

(defun nnus-summary--cache-find (snap start end &optional must-idx)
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

(defun nnus-summary-core--subseq-opt (vec beg end)
  "Return sub-vector `[BEG, END)' of VEC when VEC is long enough."
  (when (and (vectorp vec) (>= (length vec) end))
    (cl-subseq vec beg end)))

(defun nnus-summary-core--estimate-banner-lines ()
  "Return estimated visual line count for active top banners."
  (let ((banners (nnus-summary-core--active-banners)))
    (if (null banners)
        0
      (let* ((win (get-buffer-window (current-buffer) t))
             (w (if (window-live-p win)
                    (max 36 (1- (window-body-width win)))
                  80))
             (inner (max 16 (- w 4)))
             (cnt 0))
        (dolist (bn banners cnt)
          (setq cnt (+ cnt (length
                            (split-string
                             (nnus-render-wrap-text (cdr bn) inner)
                             "\n")))))))))

(defun nnus-summary-core--pack-slice-bounds
    (s-rows s-start view-start avail-lines target-index)
  "Compute `(REL-BEG . REL-END)' packing S-ROWS within AVAIL-LINES.
S-START is the snapshot index of `S-ROWS[0]'; VIEW-START is the
desired top index.  Anchors around TARGET-INDEX so TARGET-INDEX stays
visible even on multi-line layouts or at the bottom of the snapshot."
  (let* ((s-len (length s-rows))
         (layout (nnus-summary-effective-layout))
         (win (get-buffer-window (current-buffer) t))
         (graphic-p (display-graphic-p
                     (and (window-live-p win) (window-frame win))))
         (ep nnus-summary-entry-padding)
         (ip nnus-summary-thread-inner-padding)
         ;; Include a small rounding cushion (~1 px on 15-19 px fonts)
         ;; so GUI sub-line separators never overflow `window-body-height'.
         (ep-eff (if (and graphic-p (numberp ep) (> ep 0))
                     (+ ep 0.06)
                   0.0))
         (ip-eff (if (and graphic-p (numberp ip) (> ip 0))
                     (+ ip 0.06)
                   0.0)))
    (if (= s-len 0)
        (cons 0 0)
      (cl-labels
          ((base-h (k)
             (let* ((r (aref s-rows k))
                    (d (aref r 1))
                    (col (/= (logand (aref r 2)
                                     nnus-tflag-collapsed)
                             0)))
               (pcase layout
                 ('two-line 2.0)
                 ('single-line 1.0)
                 (_ (if (and (= d 0) (not col)) 2.0 1.0)))))
           (gap-h (k)
             (if (and (eq layout 'thread)
                      (> (aref (aref s-rows k) 1) 0))
                 ip-eff
               ep-eff)))
        (let* ((t-rel (max 0 (min (1- s-len) (- target-index s-start))))
               (lo (max 0 (min t-rel (- view-start s-start))))
               (budget (max 1.0 (float avail-lines)))
               (used (base-h lo))
               (i (1+ lo)))
          ;; Sum heights from `lo' through `t-rel'.
          (while (<= i t-rel)
            (setq used (+ used (gap-h i) (base-h i))
                  i (1+ i)))
          ;; Advance `lo' if `t-rel' would overflow the viewport.
          (while (and (< lo t-rel) (> used budget))
            (setq used (- used (base-h lo) (gap-h (1+ lo)))
                  lo (1+ lo)))
          ;; Pack forward below `t-rel'.
          (let ((hi (1+ t-rel))
                (done nil))
            (while (and (< hi s-len) (not done))
              (let ((h (+ (gap-h hi) (base-h hi))))
                (if (<= (+ used h) budget)
                    (setq used (+ used h)
                          hi (1+ hi))
                  (setq done t))))
            ;; At snapshot bottom, backfill upward while budget remains.
            (when (= hi s-len)
              (let ((back-done nil))
                (while (and (> lo 0) (not back-done))
                  (let ((h (+ (base-h (1- lo)) (gap-h lo))))
                    (if (<= (+ used h) budget)
                        (setq used (+ used h)
                              lo (1- lo))
                      (setq back-done t))))))
            (cons lo hi)))))))

(defun nnus-summary-core--avail-visual-lines (page-h blines)
  "Return available visual line budget for PAGE-H minus BLINES.
On graphic frames when PAGE-H matches the live window height, uses
exact pixel height divided by `frame-char-height' (with a small
safety margin) so the viewport fills the window without overflowing."
  (let* ((win (get-buffer-window (current-buffer) t))
         (frame (and (window-live-p win) (window-frame win)))
         (base (max 2 (- (max 4 page-h) blines))))
    (if (and frame (display-graphic-p frame)
             (eql page-h (nnus-summary-page-height)))
        (let* ((ch (max 1 (frame-char-height frame)))
               (px (window-body-height win t))
               (chrome (if nnus-ui-use-header-line 0 2))
               (exact (- (/ (float px) (float ch))
                         chrome blines 0.1)))
          (max 2.0 exact))
      base)))

(defun nnus-summary-apply-slice
    (slice view-start page-h target-index)
  "Render SLICE packed into PAGE-H visual lines around TARGET-INDEX.
VIEW-START hints the desired top snapshot index.  Maintains the
four-argument signature for external tests and differential harnesses."
  (let* ((st (nnus-summary-st))
         (total (plist-get slice :total))
         (s-start (plist-get slice :start))
         (s-rows (plist-get slice :rows))
         (s-guides (plist-get slice :guides))
         (s-origins (plist-get slice :origins)))
    (when (plist-member slice :writeback-pending)
      (setf (nnus-summary-s-writeback-pending st)
            (or (plist-get slice :writeback-pending) 0)))
    (when (plist-member slice :writeback-failed)
      (setf (nnus-summary-s-writeback-failed st)
            (or (plist-get slice :writeback-failed) 0)))
    (when (plist-member slice :like-fallback)
      (setf (nnus-summary-s-search-like-fallback st)
            (and (plist-get slice :like-fallback) t)))
    (let* ((blines (nnus-summary-core--estimate-banner-lines))
           (avail (nnus-summary-core--avail-visual-lines
                   page-h blines))
           (bounds (nnus-summary-core--pack-slice-bounds
                    s-rows s-start view-start avail target-index))
           (rel-beg (car bounds))
           (rel-end (cdr bounds))
           (clamped-start (+ s-start rel-beg))
           (vis-rows (cl-subseq s-rows rel-beg rel-end))
           (vis-n (length vis-rows))
           (vis-guides (if (and (vectorp s-guides)
                                (>= (length s-guides) rel-end))
                           (cl-subseq s-guides rel-beg rel-end)
                         (make-vector vis-n "")))
           (vis-origins (nnus-summary-core--subseq-opt
                         s-origins rel-beg rel-end))
           (clamped-target
            (if (> vis-n 0)
                (max clamped-start
                     (min target-index (+ clamped-start vis-n -1)))
              0)))
      (setf nnus-summary-total total
            nnus-summary-start-index clamped-start
            nnus-summary-rows vis-rows
            (nnus-summary-s-guides st) vis-guides
            nnus-summary-origins vis-origins
            (nnus-summary-s-thread-meta st)
            (nnus-summary-core--subseq-opt
             (plist-get slice :thread-meta) rel-beg rel-end)
            (nnus-summary-s-labels st)
            (nnus-summary-core--subseq-opt
             (plist-get slice :labels) rel-beg rel-end)
            (nnus-summary-s-recipients st)
            (nnus-summary-core--subseq-opt
             (plist-get slice :recipients) rel-beg rel-end)
            (nnus-summary-s-revisions st)
            (nnus-summary-core--subseq-opt
             (plist-get slice :revisions) rel-beg rel-end)
            (nnus-summary-s-updated st)
            (nnus-summary-core--subseq-opt
             (plist-get slice :updated) rel-beg rel-end)
            (nnus-summary-s-rsv st)
            (nnus-summary-core--subseq-opt
             (plist-get slice :rsv) rel-beg rel-end)
            (nnus-summary-s-last-page-h st) page-h
            nnus-summary-anchor-index clamped-target
            nnus-summary-anchor-aid
            (when (> vis-n 0)
              (nnus-summary-row-aid
               (aref vis-rows (- clamped-target clamped-start)))))
      (unless (nnus-summary-refresh-viewport-in-place)
        (nnus-summary-refresh-buffer (current-buffer)))
      (nnus-summary-goto-index clamped-target))))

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

(cl-defun nnus-summary-fetch-and-cache
    (&key anchor artnum at prev-index before after)
  "Fetch a window slice from `nnusd', cache it, and return slice plist.
ANCHOR, ARTNUM, AT, PREV-INDEX, BEFORE, and AFTER map directly to
the corresponding `view.window' RPC parameters."
  (let* ((page-h (nnus-summary-page-height))
         (bef (or before page-h))
         (aft (or after (* 2 page-h)))
         (params (list :view nnus-summary-view
                       :snap nnus-summary-snap
                       :before bef
                       :after aft)))
    (when anchor
      (setq params (plist-put params :anchor anchor)))
    (when artnum
      (setq params (plist-put params :artnum artnum)))
    (when at
      (setq params (plist-put params :at at)))
    (when prev-index
      (setq params (plist-put params :prev_index prev-index)))
    (let* ((res (nnus-summary-rpc-with-snap-retry
                 "view.window" params))
           (snap (plist-get res :snap))
           (rows (or (plist-get res :rows) []))
           (guides (or (plist-get res :guides) []))
           (origins (plist-get res :origins))
           (total (or (plist-get res :total) 0))
           (idx (or (plist-get res :index) 0))
           (anc (plist-get res :anchor))
           (s-start
            (or (plist-get res :start_index)
                (max 0 (- idx
                          (or (cl-position
                               anc rows
                               :key #'nnus-summary-row-aid)
                              0)))))
           (slice (list :snap snap
                        :start s-start
                        :end (+ s-start (length rows))
                        :index idx
                        :anchor anc
                        :total total
                        :fallback (eq (plist-get res :fallback) t)
                        :rows rows
                        :guides guides
                        :origins origins
                        :thread-meta (plist-get res :thread_meta)
                        :labels (plist-get res :labels)
                        :recipients (plist-get res :recipients)
                        :revisions (plist-get res :revisions)
                        :updated (plist-get res :updated)
                        :rsv (plist-get res :rsv)
                        :writeback-pending
                        (or (plist-get res :writeback_pending) 0)
                        :writeback-failed
                        (or (plist-get res :writeback_failed) 0)
                        :like-fallback
                        (eq (plist-get res :like_fallback) t))))
      (setq nnus-summary-snap snap
            nnus-summary-total total)
      (nnus-summary--cache-put slice)
      slice)))

(defun nnus-summary-show-index (target-index &optional screen-row)
  "Display global TARGET-INDEX, placing it near logical SCREEN-ROW."
  (let* ((st (nnus-summary-st))
         (total nnus-summary-total)
         (page-h (nnus-summary-page-height))
         (vis-n (nnus-summary-visible-count)))
    (if (<= total 0)
        (progn
          (setf nnus-summary-rows []
                (nnus-summary-s-guides st) []
                nnus-summary-origins nil
                (nnus-summary-s-thread-meta st) nil
                (nnus-summary-s-labels st) nil
                (nnus-summary-s-recipients st) nil
                (nnus-summary-s-revisions st) nil
                (nnus-summary-s-updated st) nil
                (nnus-summary-s-rsv st) nil
                (nnus-summary-s-row-spans st) []
                nnus-summary-start-index 0
                nnus-summary-anchor-index 0
                nnus-summary-anchor-aid nil)
          (nnus-summary-refresh-buffer (current-buffer)))
      (let* ((clamped (max 0 (min (1- total) target-index)))
             (desired-start
              (if screen-row
                  (max 0 (min clamped (- clamped screen-row)))
                (cond
                 ((< clamped nnus-summary-start-index) clamped)
                 ((>= clamped (+ nnus-summary-start-index vis-n))
                  (max 0 (- clamped (max 0 (1- vis-n)))))
                 (t nnus-summary-start-index))))
             (desired-end (min total (+ desired-start
                                        (max vis-n page-h 1))))
             (cached (nnus-summary--cache-find
                      nnus-summary-snap desired-start desired-end
                      clamped)))
        (if cached
            (nnus-summary-apply-slice
             cached desired-start page-h clamped)
          (let* ((n (length nnus-summary-rows))
                 (edge-aid
                  (cond
                   ((= n 0) nnus-summary-anchor-aid)
                   ((>= clamped (+ nnus-summary-start-index n))
                    (nnus-summary-row-aid
                     (aref nnus-summary-rows (1- n))))
                   ((< clamped nnus-summary-start-index)
                    (nnus-summary-row-aid
                     (aref nnus-summary-rows 0)))
                   (t nnus-summary-anchor-aid)))
                 (edge-idx
                  (cond
                   ((= n 0) nnus-summary-anchor-index)
                   ((>= clamped (+ nnus-summary-start-index n))
                    (+ nnus-summary-start-index (1- n)))
                   ((< clamped nnus-summary-start-index)
                    nnus-summary-start-index)
                   (t nnus-summary-anchor-index)))
                 (delta (- clamped edge-idx))
                 (before (if (< delta 0)
                             (+ (- delta) page-h)
                           page-h))
                 (after (if (> delta 0)
                            (+ delta (* 2 page-h))
                          (* 2 page-h)))
                 (slice
                  (cond
                   ((= clamped 0)
                    (nnus-summary-fetch-and-cache
                     :at "first" :before 0 :after (* 2 page-h)))
                   ((= clamped (1- total))
                    (nnus-summary-fetch-and-cache
                     :at "last" :before (* 2 page-h) :after 0))
                   (t
                    (nnus-summary-fetch-and-cache
                     :anchor edge-aid
                     :prev-index clamped
                     :before before
                     :after after)))))
            (nnus-summary-apply-slice
             slice desired-start page-h clamped)))))))

(defun nnus-summary-adopt-snap
    (next-snap &optional keep-screen-row anchor-override in-place)
  "Switch active snapshot to NEXT-SNAP, preserving current anchor.
When KEEP-SCREEN-ROW is non-nil, keep the anchor on its current
screen row.  When ANCHOR-OVERRIDE is non-nil, anchor at that `aid'.
When IN-PLACE is non-nil, keep existing block widgets so the
viewport updates in place without a full `textui-refresh'."
  (let* ((st (nnus-summary-st))
         (anchor (or anchor-override nnus-summary-anchor-aid))
         (prev-idx nnus-summary-anchor-index)
         (screen-row
          (and keep-screen-row
               (max 0 (- nnus-summary-anchor-index
                         nnus-summary-start-index))))
         (page-h (nnus-summary-page-height))
         (vis-n (nnus-summary-visible-count)))
    (setf nnus-summary-snap next-snap
          nnus-summary-snap-next nil
          nnus-summary-pending-new 0
          (nnus-summary-s-window-cache st) nil
          (nnus-summary-s-row-cache-sig st) nil)
    (unless in-place
      (setf (nnus-summary-s-rows-widget st) nil
            (nnus-summary-s-footer-widget st) nil))
    (let* ((slice
            (if anchor
                (nnus-summary-fetch-and-cache
                 :anchor anchor
                 :prev-index prev-idx
                 :before page-h
                 :after (* 2 page-h))
              (nnus-summary-fetch-and-cache
               :at "first-unread"
               :before page-h
               :after (* 2 page-h))))
           (idx (plist-get slice :index))
           (start (if screen-row
                      (max 0 (- idx screen-row))
                    (max 0 (- idx (/ vis-n 4))))))
      (nnus-summary-apply-slice slice start page-h idx)
      (when in-place
        (unless (nnus-summary-repaint-header)
          (nnus-summary-refresh-buffer (current-buffer)))))))

;;;; Resize Debounce and Daemon View Lifecycle

(defun nnus-summary-on-resize (&optional _frame)
  "Debounced handler for Summary window size changes."
  (when (timerp (nnus-summary-s-resize-timer (nnus-summary-st)))
    (cancel-timer (nnus-summary-s-resize-timer (nnus-summary-st))))
  (let ((buf (current-buffer)))
    (setf (nnus-summary-s-resize-timer (nnus-summary-st))
          (run-at-time
           0.05 nil
           (lambda ()
             (when (buffer-live-p buf)
               (with-current-buffer buf
                 (let ((st (nnus-summary-st)))
                   (setf (nnus-summary-s-resize-timer st) nil)
                   (when (and nnus-summary-view
                              (> nnus-summary-total 0))
                     (let* ((win (get-buffer-window buf t))
                            (w (and (window-live-p win)
                                    (max 0 (1- (window-body-width
                                                win)))))
                            (page-h (nnus-summary-page-height)))
                       (when (or (not (eql page-h
                                           (nnus-summary-s-last-page-h
                                            st)))
                                 (not (and (boundp 'textui--last-width)
                                           (eql w textui--last-width))))
                         (let ((row (max 0 (- nnus-summary-anchor-index
                                              nnus-summary-start-index))))
                           (nnus-summary-show-index
                            nnus-summary-anchor-index row)))))))))))))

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

;;;; Interactive Virtual Line Motion (Using Logical Visible Count)

(defun nnus-summary-next-line (&optional n)
  "Move down N logical articles in `*nnus-summary*', fetching slices.
With numeric prefix N, step N articles (backward when negative).
Honors `nnus-summary-scroll-margin' relative to the visible logical
article count."
  (interactive "p")
  (when (> nnus-summary-total 0)
    (let* ((step (or n 1))
           (cur (or (nnus-summary-index-at-point)
                    nnus-summary-anchor-index))
           (target (max 0 (min (1- nnus-summary-total)
                               (+ cur step))))
           (vis-n (nnus-summary-visible-count))
           (margin (min (max 0 nnus-summary-scroll-margin)
                        (/ (max 0 (1- vis-n)) 2)))
           (win-end (+ nnus-summary-start-index
                       (length nnus-summary-rows))))
      (cond
       ((and (> step 0)
             (> margin 0)
             (< win-end nnus-summary-total)
             (>= target (- win-end margin)))
        (nnus-summary-show-index target (max 0 (- vis-n 1 margin))))
       ((and (< step 0)
             (> margin 0)
             (> nnus-summary-start-index 0)
             (< target (+ nnus-summary-start-index margin)))
        (nnus-summary-show-index target margin))
       ((nnus-summary-goto-index target)
        nil)
       (t
        (nnus-summary-show-index target))))))

(defun nnus-summary-previous-line (&optional n)
  "Move up N logical articles in `*nnus-summary*', fetching slices.
With numeric prefix N, step backward N articles."
  (interactive "p")
  (nnus-summary-next-line (- (or n 1))))

;;;; Point-Only Unread and Subject Navigation (`M-n', `M-p', `G g')

(defun nnus-summary-step-nav (dir pred count &optional quiet)
  "Jump point via `view.next' in DIR matching PRED by COUNT.
Returns the target `aid' when found, or nil if none exists.  When
QUIET is non-nil, suppress the no-more-articles message."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((n (max 1 (abs (or count 1))))
         (eff-dir (if (< (or count 1) 0) (- dir) dir))
         (params (list :view nnus-summary-view
                       :snap nnus-summary-snap
                       :dir eff-dir
                       :pred pred
                       :n n)))
    (when nnus-summary-anchor-aid
      (setq params (plist-put params :from nnus-summary-anchor-aid)))
    (let* ((res (nnus-summary-rpc-with-snap-retry "view.next" params))
           (aid (plist-get res :article_id))
           (idx (plist-get res :index)))
      (if (and aid idx)
          (progn
            (unless (nnus-summary-goto-index idx)
              (nnus-summary-show-index
               idx (/ (nnus-summary-visible-count) 3)))
            aid)
        (unless quiet
          (message "No more %s articles" pred))
        nil))))

;;;; Region Selection (GUI Padding-Line Safe) and Marks RPC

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

(defun nnus-summary-apply-marks
    (op targets &optional scope include-protected unread-only)
  "Call `marks.apply' for OP and TARGETS, syncing local rows and header.
SCOPE, INCLUDE-PROTECTED, and UNREAD-ONLY pass optional RPC modifiers.
Returns the daemon response plist."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary-view
                      :op op)))
    (when targets
      (setq params (plist-put params :targets targets)))
    (when scope
      (setq params (plist-put params :scope scope)))
    (when include-protected
      (setq params (plist-put params :include_protected t)))
    (when unread-only
      (setq params (plist-put params :unread_only t)))
    (let* ((res (car (nnus-ipc-call "marks.apply" params)))
           (unread (plist-get res :unread))
           (resolved (or (plist-get res :resolved) []))
           (pcount (plist-get res :process_count))
           (prev-pcount nnus-summary-process-count))
      (when (integerp unread)
        (setq nnus-summary-unread unread))
      (when (integerp pcount)
        (setq nnus-summary-process-count pcount))
      (if (and (> prev-pcount 0) (eql nnus-summary-process-count 0))
          (nnus-summary-apply-local-mflags
           resolved
           (lambda (mf)
             (logand (nnus-summary-mflags-for-op mf op)
                     (lognot nnus-mflag-processable))))
        (nnus-summary-apply-local-mflags
         resolved
         (lambda (mf) (nnus-summary-mflags-for-op mf op))))
      (unless (nnus-summary-repaint-header)
        (nnus-summary-refresh-buffer (current-buffer))
        (nnus-summary-goto-index nnus-summary-anchor-index))
      (when (/= prev-pcount nnus-summary-process-count)
        (nnus-summary-repaint-footer))
      res)))

;;;; Process/Prefix (`#`, `M P *`, `T #`, `M-&`, `&`) and Async Ops

(defun nnus-summary-process-rpc
    (op &optional targets pattern field unmark backward)
  "Call `view.process' for OP and optional TARGETS/PATTERN/FIELD.
UNMARK and BACKWARD control regexp unmarking and reverse match order.
Returns the daemon response plist."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary-view :op op)))
    (when targets
      (setq params (plist-put params :targets targets)))
    (when pattern
      (setq params (plist-put params :pattern pattern)))
    (when field
      (setq params (plist-put params :field field)))
    (when unmark
      (setq params (plist-put params :unmark t)))
    (when backward
      (setq params (plist-put params :backward t)))
    (let* ((res (car (nnus-ipc-call "view.process" params)))
           (cnt (or (plist-get res :count) 0)))
      (setq nnus-summary-process-count cnt)
      (nnus-summary-repaint-footer)
      res)))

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

(defun nnus-summary-run-view-op-async
    (method params status on-ok err-fallback)
  "Dispatch view RPC METHOD with PARAMS asynchronously for current view.
Displays STATUS while running, runs ON-OK with the decoded result when
the view and sequence still match, or logs ERR-FALLBACK on RPC error."
  (let* ((buf (current-buffer))
         (vid nnus-summary-view)
         (seq (nnus-summary-s-view-op-seq (nnus-summary-st))))
    (setq nnus-summary-status status)
    (nnus-summary-repaint-header)
    (nnus-ipc-call-async
     method params
     (lambda (res _blob)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary-view buf))
                  (eql seq (nnus-summary-s-view-op-seq
                            (nnus-summary-st buf))))
         (with-current-buffer buf
           (setq nnus-summary-status nil)
           (funcall on-ok res))))
     (lambda (err)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary-view buf))
                  (eql seq (nnus-summary-s-view-op-seq
                            (nnus-summary-st buf))))
         (with-current-buffer buf
           (setq nnus-summary-status nil)
           (nnus-summary-repaint-header)
           (message "nnus: %s"
                    (or (plist-get err :msg)
                        (plist-get err :code)
                        err-fallback))))))
    nil))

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

(defun nnus-summary-set-job-status (job status)
  "Record active background JOB and banner STATUS in `*nnus-summary*'."
  (setq nnus-summary-sync-job job
        nnus-summary-status status)
  (nnus-summary-repaint-header))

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

(provide 'nnus-summary-core)
;;; nnus-summary-core.el ends here
