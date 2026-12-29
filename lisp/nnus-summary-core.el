;;; nnus-summary-core.el --- Summary state, renderer, and cache -*- lexical-binding: t; -*-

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

;; Core state, declarative column renderer, sticky 4-zone
;; `header-line-format', 3-window prefetch cache, and shared view/mark
;; RPC primitives for `*nnus-summary*'.
;;
;; This module sits at the base of the Summary module DAG
;; (`nnus-summary-core' <- `nnus-summary-marks' / `nnus-summary-ops'
;; <- `nnus-summary') with zero circular `require's and zero
;; cross-file `--' private accesses.  Summary row layout uses fixed
;; `(space :align-to COL)' spacers and pre-cached glyph tables from
;; `nnus-render' so hot-path scrolling never calls `string-pixel-width'
;; or dynamic icon generators.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(declare-function nnus-summary-save-article-mail "nnus-summary-ops"
                  (&optional arg))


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
  "Default thread display layout when opening `*nnus-summary*'."
  :type '(choice (const :tag "Threaded" threaded)
                 (const :tag "Flat" flat))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(threaded flat)))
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
  "Format string passed to `format-time-string' for Summary dates."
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

(defconst nnus-summary-core--valid-columns
  '(marks date lines score author badges subject)
  "Valid column keys accepted by `nnus-summary-columns'.")

(defun nnus-summary-core--set-columns (sym val)
  "Validate and set `nnus-summary-columns' SYM to VAL."
  (cond
   ((memq val '(modern classic))
    (set-default sym val))
   ((and (listp val) (> (length val) 0)
         (cl-every
          (lambda (item)
            (let ((k (if (consp item) (car item) item)))
              (memq k nnus-summary-core--valid-columns)))
          val))
    (set-default sym val))
   (t
    (user-error
     "Invalid `%s': expected `modern', `classic', or column list"
     sym))))

(defcustom nnus-summary-columns 'modern
  "Declarative column layout for `*nnus-summary*'.
Accepts `modern' (balanced marks, smart date, author, subject with
inline MIME badges), `classic' (marks, ISO date, line count, author,
subject), or a custom list of column keys (`marks', `date', `lines',
`score', `author', `badges', `subject') or `(KEY . PLIST)' specs."
  :type '(choice
          (const :tag "Modern layout" modern)
          (const :tag "Classic layout" classic)
          (repeat (choice
                   (const marks)
                   (const date)
                   (const lines)
                   (const score)
                   (const author)
                   (const badges)
                   (const subject)
                   (cons symbol plist))))
  :set #'nnus-summary-core--set-columns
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

;;;; Bitmask constants matching `nnus-thread' wire flags


(defconst nnus-summary-async-view-threshold 5000
  "Row-count threshold above which heavy view ops run asynchronously.")

;;;; Buffer-local Summary view state

(cl-defstruct (nnus-summary-state
               (:constructor nnus-summary-make-state)
               (:conc-name nnus-summary-s-)
               (:copier nil))
  "Internal per-buffer rendering, cache, and sequence state for Summary."
  (open-seq 0)
  (search-seq 0)
  (view-op-seq 0)
  (server-name "")
  (all nil)
  (last nil)
  (ephemeral nil)
  (search-scope nil)
  (search-partial nil)
  (search-unindexed 0)
  (guides [])
  (window-cache nil)
  (pending-spans nil)
  (metrics-width nil)
  (metrics nil)
  (resize-timer nil)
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

;;;; Positional row accessors (matching `view.window' wire layout)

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
  (if (> (length row) 9)
      (or (aref row 9) 0)
    0))

;;;; Gnus-aligned article count prompting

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

;;;; Column formatting and modern declarative rendering (no pixel width)

(defun nnus-summary-core--sanitize (str)
  "Replace control characters in STR with single spaces."
  (if (and (stringp str)
           (string-match-p "[\000-\037\177]" str))
      (replace-regexp-in-string "[\000-\037\177]+" " " str)
    (or str "")))

(defun nnus-summary-core--fit-width (str max-width)
  "Truncate STR to MAX-WIDTH display columns using fast ASCII path."
  (let ((clean (nnus-summary-core--sanitize str)))
    (if (<= max-width 0)
        ""
      (if (and (<= (string-bytes clean) max-width)
               (= (string-bytes clean) (length clean)))
          clean
        (if (= (string-bytes clean) (length clean))
            (if (> (length clean) max-width)
                (concat (substring clean 0 (max 0 (1- max-width)))
                        "~")
              clean)
          (truncate-string-to-width clean max-width nil nil "~"))))))

(defun nnus-summary-core--pad-right-align (str width)
  "Right-align ASCII string STR within WIDTH columns using spaces."
  (let ((pad (- width (length str))))
    (if (> pad 0)
        (concat (make-string pad ?\s) str)
      str)))

(defvar nnus-summary-core--plist-date
  '(face nnus-summary-date read-only t front-sticky t)
  "Shared text property list for Summary date cells.")

(defvar nnus-summary-core--plist-lines
  '(face nnus-summary-lines read-only t front-sticky t)
  "Shared text property list for Summary line-count and score cells.")

(defvar nnus-summary-core--plist-author
  '(face nnus-summary-author read-only t front-sticky t)
  "Shared text property list for Summary author cells.")

(defvar nnus-summary-core--plist-tree
  '(face nnus-summary-tree read-only t front-sticky t)
  "Shared text property list for Summary thread guide prefixes.")

(defvar nnus-summary-core--plist-nl
  '(read-only t front-sticky t)
  "Shared text property list for Summary line terminators.")

(defvar nnus-summary-core--face-plists
  '((nnus-summary-unread
     face nnus-summary-unread mouse-face highlight
     read-only t front-sticky t)
    (nnus-summary-read
     face nnus-summary-read mouse-face highlight
     read-only t front-sticky t)
    (nnus-summary-ticked
     face nnus-summary-ticked mouse-face highlight
     read-only t front-sticky t)
    (nnus-summary-dormant
     face nnus-summary-dormant mouse-face highlight
     read-only t front-sticky t)
    (nnus-summary-sparse
     face nnus-summary-sparse mouse-face highlight
     read-only t front-sticky t)
    (nnus-summary-killed
     face nnus-summary-killed mouse-face highlight
     read-only t front-sticky t)
    (nnus-summary-mark
     face nnus-summary-mark read-only t front-sticky t)
    (nnus-summary-persistent
     face nnus-summary-persistent read-only t front-sticky t)
    (nnus-summary-badge-attachment
     face nnus-summary-badge-attachment read-only t front-sticky t)
    (nnus-summary-badge-patch
     face nnus-summary-badge-patch read-only t front-sticky t)
    (nnus-summary-badge-signed
     face nnus-summary-badge-signed read-only t front-sticky t)
    (nnus-summary-badge-encrypted
     face nnus-summary-badge-encrypted read-only t front-sticky t)
    (nnus-ui-accent
     face nnus-ui-accent read-only t front-sticky t)
    (nnus-ui-positive
     face nnus-ui-positive read-only t front-sticky t)
    (nnus-ui-warning
     face nnus-ui-warning read-only t front-sticky t)
    (nnus-ui-negative
     face nnus-ui-negative read-only t front-sticky t)
    (nnus-ui-info
     face nnus-ui-info read-only t front-sticky t)
    (nnus-ui-muted
     face nnus-ui-muted read-only t front-sticky t))
  "Alist mapping Summary semantic faces to shared property lists.")

(defsubst nnus-summary-core--face-plist (face)
  "Return shared text property list for semantic FACE."
  (or (cdr (assq face nnus-summary-core--face-plists))
      (list 'face face 'read-only t 'front-sticky t)))

(defun nnus-summary-core--column-specs (width)
  "Return normalized column specifications for WIDTH."
  (let ((author-w (if (>= width 90) 20 (if (>= width 78) 16 14))))
    (cond
     ((eq nnus-summary-columns 'classic)
      `((marks 3)
        (date 10)
        (lines 5)
        (author ,author-w :min 10)
        (subject :grow t :min 14)))
     ((eq nnus-summary-columns 'modern)
      `((marks 3)
        (date 10)
        (author ,author-w :min 10)
        (subject :grow t :min 16)))
     ((listp nnus-summary-columns)
      (mapcar
       (lambda (item)
         (if (consp item)
             (let* ((id (car item))
                    (rest (cdr item)))
               (cond
                ((integerp (car rest)) item)
                ((plist-get rest :width)
                 (append (list id (plist-get rest :width)) rest))
                ((or (plist-get rest :flex) (plist-get rest :grow))
                 (append (list id :grow t) rest))
                (t (list id :grow t))))
           (pcase item
             ('marks '(marks 3))
             ('date '(date 10))
             ('lines '(lines 5))
             ('score '(score 5))
             ('badges '(badges 6))
             ('author `(author ,author-w :min 10))
             ('subject '(subject :grow t :min 14))
             (_ (list item 8)))))
       nnus-summary-columns))
     (t
      `((marks 3)
        (date 10)
        (author ,author-w :min 10)
        (subject :grow t :min 16))))))

(defun nnus-summary-core--column-metrics (width)
  "Return cached declarative column layout metrics for WIDTH."
  (let* ((w (max 48 (or width 80)))
         (st (nnus-summary-st))
         (gstyle (nnus-render-effective-glyph-style))
         (sig (list w nnus-summary-columns nnus-summary-date-style
                    nnus-summary-author-style
                    nnus-summary-thread-guide-style gstyle)))
    (unless (equal (nnus-summary-s-metrics-width st) sig)
      (let* ((classic-p (eq nnus-summary-columns 'classic))
             (specs (nnus-summary-core--column-specs w))
             (resolved (nnus-render-resolve-columns specs w 1))
             (has-badges nil)
             (cols nil)
             (idx 0))
        (dolist (entry resolved)
          (let* ((key (plist-get entry :id))
                 (col (plist-get entry :col))
                 (cw (plist-get entry :width))
                 (sp (when (> idx 0)
                       (list 'display `(space :align-to ,col)
                             'read-only t 'front-sticky t))))
            (when (eq key 'badges)
              (setq has-badges t))
            (push (vector key col cw sp) cols)
            (setq idx (1+ idx))))
        (setf (nnus-summary-s-metrics-width st) sig
              (nnus-summary-s-metrics st)
              (list :width w
                    :classic-p classic-p
                    :gstyle gstyle
                    :gtbl (nnus-render-glyph-table gstyle)
                    :has-badges has-badges
                    :cols (vconcat (nreverse cols))))))
    (nnus-summary-s-metrics st)))

(defun nnus-summary-core--mark-slots (mflags classic-p gtbl)
  "Return `(TEXT F1 F2 F3)' for the 3-column mark slot of MFLAGS.
When CLASSIC-P is non-nil or GTBL is ASCII, emit classic Gnus ASCII
mark letters; otherwise emit pre-cached single-column glyphs from
GTBL."
  (let* ((sparse (/= (logand mflags nnus-mflag-sparse) 0))
         (ticked (/= (logand mflags nnus-mflag-ticked) 0))
         (dormant (/= (logand mflags nnus-mflag-dormant) 0))
         (unread (/= (logand mflags nnus-mflag-unread) 0))
         (killed (/= (logand mflags nnus-mflag-killed) 0))
         (exp (/= (logand mflags nnus-mflag-expirable) 0))
         (unseen (/= (logand mflags nnus-mflag-unseen) 0))
         (replied (/= (logand mflags nnus-mflag-replied) 0))
         (forwarded (/= (logand mflags nnus-mflag-forwarded) 0))
         (saved (/= (logand mflags nnus-mflag-saved) 0))
         (persist (/= (logand mflags nnus-mflag-persistent) 0))
         (download (/= (logand mflags nnus-mflag-downloadable) 0))
         (proc (/= (logand mflags nnus-mflag-processable) 0)))
    (if (or classic-p (eq (nnus-render-effective-glyph-style) 'ascii))
        (let ((c1 (cond
                   (sparse "?") (ticked "!") (dormant "?")
                   (exp "E") (killed "K") (unread " ") (t "O")))
              (c2 (cond
                   (replied "A") (forwarded "F") (saved "S")
                   (unseen ".") (t " ")))
              (c3 (cond
                   (proc "#") (persist "*") (download "%") (t " ")))
              (face (cond
                     (sparse 'nnus-summary-sparse)
                     (ticked 'nnus-summary-ticked)
                     (persist 'nnus-summary-persistent)
                     (t 'nnus-summary-mark))))
          (list (concat c1 c2 c3) face face face))
      (let ((c1 (cond
                 (sparse (nnus-render-glyph 'sparse gtbl))
                 (ticked (nnus-render-glyph 'ticked gtbl))
                 (dormant (nnus-render-glyph 'dormant gtbl))
                 (exp (nnus-render-glyph 'expirable gtbl))
                 (killed (nnus-render-glyph 'killed gtbl))
                 (unread (nnus-render-glyph 'unread gtbl))
                 (t (nnus-render-glyph 'read gtbl))))
            (f1 (cond
                 (sparse 'nnus-summary-sparse)
                 (ticked 'nnus-summary-ticked)
                 (dormant 'nnus-summary-dormant)
                 (exp 'nnus-ui-negative)
                 (killed 'nnus-summary-killed)
                 (unread 'nnus-ui-accent)
                 (t 'nnus-summary-read)))
            (c2 (cond
                 (replied (nnus-render-glyph 'replied gtbl))
                 (forwarded (nnus-render-glyph 'forwarded gtbl))
                 (saved (nnus-render-glyph 'saved gtbl))
                 (unseen (nnus-render-glyph 'unseen gtbl))
                 (t " ")))
            (f2 (cond
                 (replied 'nnus-ui-positive)
                 (forwarded 'nnus-ui-info)
                 (saved 'nnus-summary-mark)
                 (unseen 'nnus-ui-info)
                 (t 'nnus-summary-mark)))
            (c3 (cond
                 (proc (nnus-render-glyph 'process gtbl))
                 (persist (nnus-render-glyph 'persistent gtbl))
                 (download (nnus-render-glyph 'downloadable gtbl))
                 (t " ")))
            (f3 (cond
                 (proc 'nnus-ui-warning)
                 (persist 'nnus-summary-persistent)
                 (download 'nnus-ui-info)
                 (t 'nnus-summary-mark))))
        (list (concat c1 c2 c3) f1 f2 f3)))))

(defun nnus-summary-core--subject-face (mflags)
  "Return the primary semantic face for a Summary row's MFLAGS."
  (cond
   ((/= (logand mflags nnus-mflag-sparse) 0)
    'nnus-summary-sparse)
   ((/= (logand mflags nnus-mflag-ticked) 0)
    'nnus-summary-ticked)
   ((/= (logand mflags nnus-mflag-dormant) 0)
    'nnus-summary-dormant)
   ((/= (logand mflags nnus-mflag-killed) 0)
    'nnus-summary-killed)
   ((/= (logand mflags nnus-mflag-unread) 0)
    'nnus-summary-unread)
   (t 'nnus-summary-read)))

(defun nnus-summary-core--format-row
    (row guide gidx metrics now offset)
  "Format one positional ROW with GUIDE at GIDX using METRICS and NOW.
OFFSET is the buffer-relative start offset of the row.  Returns
`(LINE . SPAN-VEC)' where SPAN-VEC carries metadata and paint spans."
  (let* ((aid (nnus-summary-row-aid row))
         (tflags (nnus-summary-row-tflags row))
         (mflags (nnus-summary-row-mflags row))
         (mclass (nnus-summary-row-mime-class row))
         (cols (plist-get metrics :cols))
         (classic-p (plist-get metrics :classic-p))
         (gstyle (plist-get metrics :gstyle))
         (gtbl (plist-get metrics :gtbl))
         (has-badges (plist-get metrics :has-badges))
         (sface (nnus-summary-core--subject-face mflags))
         (parts nil)
         (segs nil)
         (pos offset)
         (first-face nil))
    (dotimes (ci (length cols))
      (let* ((cd (aref cols ci))
             (key (aref cd 0))
             (cw (aref cd 2))
             (sp (aref cd 3)))
        (when sp
          (push " " parts)
          (push (list pos (1+ pos) sp) segs)
          (setq pos (1+ pos)))
        (pcase key
          ('marks
           (let* ((ms (nnus-summary-core--mark-slots
                       mflags classic-p gtbl))
                  (txt (nth 0 ms))
                  (f1 (nth 1 ms))
                  (f2 (nth 2 ms))
                  (f3 (nth 3 ms))
                  (len (length txt)))
             (unless first-face (setq first-face f1))
             (push txt parts)
             (when (>= len 1)
               (push (list pos (1+ pos)
                           (nnus-summary-core--face-plist f1))
                     segs))
             (when (>= len 2)
               (push (list (1+ pos) (+ pos 2)
                           (nnus-summary-core--face-plist f2))
                     segs))
             (when (>= len 3)
               (push (list (+ pos 2) (+ pos len)
                           (nnus-summary-core--face-plist f3))
                     segs))
             (setq pos (+ pos len))))
          ('date
           (let* ((dstyle (if classic-p 'custom nnus-summary-date-style))
                  (raw-d (nnus-render-format-date
                          (nnus-summary-row-date row)
                          dstyle nnus-summary-date-format now))
                  (txt (nnus-summary-core--pad-right-align
                        (nnus-summary-core--fit-width raw-d cw) cw))
                  (end (+ pos (length txt))))
             (unless first-face (setq first-face 'nnus-summary-date))
             (push txt parts)
             (push (list pos end nnus-summary-core--plist-date) segs)
             (setq pos end)))
          ('lines
           (let* ((lines (nnus-summary-row-lines row))
                  (raw (if (> lines 0)
                           (format "%d" lines)
                         "-"))
                  (txt (nnus-summary-core--pad-right-align
                        (nnus-summary-core--fit-width raw cw) cw))
                  (end (+ pos (length txt))))
             (unless first-face (setq first-face 'nnus-summary-lines))
             (push txt parts)
             (push (list pos end nnus-summary-core--plist-lines) segs)
             (setq pos end)))
          ('score
           (let* ((sc (nnus-summary-row-score row))
                  (raw (if (/= sc 0) (format "%+d" sc) "0"))
                  (txt (nnus-summary-core--pad-right-align
                        (nnus-summary-core--fit-width raw cw) cw))
                  (end (+ pos (length txt))))
             (unless first-face (setq first-face 'nnus-summary-lines))
             (push txt parts)
             (push (list pos end nnus-summary-core--plist-lines) segs)
             (setq pos end)))
          ('author
           (let* ((raw (nnus-summary-core--sanitize
                        (nnus-summary-row-author row)))
                  (fmt (nnus-render-format-author
                        raw nnus-summary-author-style))
                  (txt (nnus-summary-core--fit-width fmt cw))
                  (end (+ pos (length txt))))
             (unless first-face (setq first-face 'nnus-summary-author))
             (push txt parts)
             (push (list pos end nnus-summary-core--plist-author) segs)
             (setq pos end)))
          ('badges
           (let* ((entry (nnus-render-mime-badge-entry mclass gstyle))
                  (btxt (car entry))
                  (bspans (cdr entry))
                  (txt (if (string-empty-p btxt)
                           ""
                         (nnus-summary-core--fit-width btxt cw)))
                  (tlen (length txt))
                  (end (+ pos tlen)))
             (unless first-face (setq first-face 'nnus-summary-mark))
             (when (> tlen 0)
               (push txt parts)
               (dolist (bs bspans)
                 (let ((sb (min tlen (nth 0 bs)))
                       (se (min tlen (nth 1 bs))))
                   (when (< sb se)
                     (push (list (+ pos sb) (+ pos se)
                                 (nnus-summary-core--face-plist
                                  (nth 2 bs)))
                           segs))))
               (setq pos end))))
          ('subject
           (let* ((gstr (nnus-render-format-guide
                         guide nnus-summary-thread-guide-style))
                  (collapsed
                   (/= (logand tflags nnus-tflag-collapsed) 0))
                  (col-pfx (if collapsed
                               (if (or classic-p (eq gstyle 'ascii))
                                   "[+] "
                                 (concat
                                  (nnus-render-glyph
                                   'thread-folded gtbl)
                                  " "))
                             ""))
                  (prefix (if (string-empty-p col-pfx)
                              gstr
                            (concat gstr col-pfx)))
                  (pref-w (string-width prefix))
                  (bentry (unless (or has-badges (= mclass 0))
                            (nnus-render-mime-badge-entry
                             mclass gstyle)))
                  (btxt (and bentry (car bentry)))
                  (bspans (and bentry (cdr bentry)))
                  (has-b (and (stringp btxt)
                              (not (string-empty-p btxt))))
                  (badge-w (if has-b (+ 2 (string-width btxt)) 0))
                  (avail (max 8 (- cw pref-w badge-w)))
                  (subj-s (nnus-summary-core--fit-width
                           (nnus-summary-row-subject row) avail))
                  (sf-pl (nnus-summary-core--face-plist sface)))
             (unless first-face (setq first-face sface))
             (when (> (length prefix) 0)
               (let ((end (+ pos (length prefix))))
                 (push prefix parts)
                 (push (list pos end nnus-summary-core--plist-tree)
                       segs)
                 (setq pos end)))
             (when (> (length subj-s) 0)
               (let ((end (+ pos (length subj-s))))
                 (push subj-s parts)
                 (push (list pos end sf-pl) segs)
                 (setq pos end)))
             (when has-b
               (push "  " parts)
               (push (list pos (+ pos 2) nnus-summary-core--plist-nl)
                     segs)
               (setq pos (+ pos 2))
               (let ((bstart pos)
                     (blen (length btxt)))
                 (push btxt parts)
                 (dolist (bs bspans)
                   (push (list (+ bstart (nth 0 bs))
                               (+ bstart (nth 1 bs))
                               (nnus-summary-core--face-plist
                                (nth 2 bs)))
                         segs))
                 (setq pos (+ pos blen)))))))))
    (push "\n" parts)
    (let ((p-nl pos)
          (p-end (1+ pos)))
      (push (list p-nl p-end nnus-summary-core--plist-nl) segs)
      (cons (apply #'concat (nreverse parts))
            (vector offset p-end aid gidx mflags tflags
                    (or first-face 'nnus-summary-mark)
                    (nreverse segs))))))

(defun nnus-summary-core--paint-one-span (from sp)
  "Paint a single Summary row span SP relative to buffer offset FROM."
  (let* ((p0 (+ from (aref sp 0)))
         (p-end (+ from (aref sp 1)))
         (aid (aref sp 2))
         (gidx (aref sp 3))
         (mflags (aref sp 4))
         (tflags (aref sp 5))
         (f0 (aref sp 6))
         (segs (aref sp 7)))
    (dolist (seg segs)
      (let ((sb (+ from (nth 0 seg)))
            (se (+ from (nth 1 seg))))
        (when (< sb se)
          (set-text-properties sb se (nth 2 seg)))))
    (when (< p0 p-end)
      (add-text-properties
       p0 (1+ p0)
       (list 'nnus-aid aid
             'nnus-index gidx
             'nnus-mflags mflags
             'nnus-tflags tflags
             'face f0
             'read-only t
             'front-sticky t)))))

;;;; TextUI custom block widgets (`define-widget')

(defun nnus-summary-core--rows-layout (widget width)
  "Build plain text and span metadata for Summary rows WIDGET at WIDTH."
  (let* ((rows (widget-get widget :rows))
         (guides (widget-get widget :guides))
         (start-index (or (widget-get widget :start-index) 0))
         (syncing (widget-get widget :syncing))
         (st (nnus-summary-st))
         (n (length rows))
         (g-len (length guides)))
    (setf (nnus-summary-s-pending-spans st) nil)
    (if (= n 0)
        (if syncing
            "  (syncing overviews in background...)\n"
          "  (no articles in view)\n")
      (let* ((m (nnus-summary-core--column-metrics width))
             (now (floor (float-time)))
             (chunks (make-vector n nil))
             (spans (make-vector n nil))
             (offset 0))
        (dotimes (i n)
          (let* ((row (aref rows i))
                 (guide (if (< i g-len) (aref guides i) ""))
                 (res (nnus-summary-core--format-row
                       row guide (+ start-index i) m now offset))
                 (line (car res))
                 (sp (cdr res)))
            (aset chunks i line)
            (aset spans i sp)
            (setq offset (aref sp 1))))
        (setf (nnus-summary-s-pending-spans st) (cons m spans))
        (apply #'concat (append chunks nil))))))

(defun nnus-summary-core--paint-rows (from to)
  "Paint row faces, spacers, and metadata properties across FROM..TO."
  (let ((inhibit-read-only t)
        (buffer-undo-list t)
        (st (nnus-summary-st)))
    (if (null (nnus-summary-s-pending-spans st))
        (set-text-properties from to
                             '(face shadow read-only t front-sticky t))
      (let ((spans (cdr (nnus-summary-s-pending-spans st))))
        (dotimes (i (length spans))
          (nnus-summary-core--paint-one-span from (aref spans i)))
        (setf (nnus-summary-s-pending-spans st) nil)))))

(defun nnus-summary-core--rows-attach (widget from to)
  "Attach `nnus-summary-rows' WIDGET to FROM..TO and paint properties."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-rows-widget (nnus-summary-st)) widget)
  (nnus-summary-core--paint-rows from to))

(define-widget 'nnus-summary-rows 'default
  "Top-level block widget rendering `*nnus-summary*' rows."
  :textui-layout #'nnus-summary-core--rows-layout
  :textui-attach #'nnus-summary-core--rows-attach)

;;;; Sticky 4-zone `header-line-format' and classic block frame layout

(defun nnus-summary-page-height ()
  "Return the number of article rows that fit in the Summary window."
  (let ((win (get-buffer-window (current-buffer) t))
        (chrome (if nnus-ui-use-header-line 0 2)))
    (if (window-live-p win)
        (max 4 (- (window-body-height win) chrome))
      20)))

(defun nnus-summary-render-header-line ()
  "Return the propertized 4-zone sticky `header-line-format' string."
  (let* ((st (nnus-summary-st))
         (search-p (and (stringp nnus-summary-search-query)
                        (not (string-empty-p nnus-summary-search-query))))
         (action
          (cond
           (search-p
            (propertize "[Search]" 'face 'nnus-header-line-action))
           ((not nnus-plugged)
            (propertize "[Offline]" 'face 'nnus-ui-warning))
           (nnus-summary-sync-job
            (propertize "[Sync]" 'face 'nnus-ui-info))
           (t
            (propertize "[Summary]" 'face 'nnus-header-line-action))))
         (info (if (and (stringp nnus-summary-group-name)
                        (not (string-empty-p nnus-summary-group-name)))
                   nnus-summary-group-name
                 "nnus"))
         (extras nil)
         (srv (nnus-summary-s-server-name st)))
    (when (and (not search-p) (stringp srv) (not (string-empty-p srv)))
      (push srv extras))
    (when (> nnus-summary-pending-new 0)
      (push (propertize (format "+%d new" nnus-summary-pending-new)
                        'face 'nnus-summary-pending)
            extras))
    (when (> nnus-summary-process-count 0)
      (push (propertize (format "#%d" nnus-summary-process-count)
                        'face 'nnus-ui-warning)
            extras))
    (when (> nnus-summary-limit-depth 0)
      (let ((lbl (nnus-summary-s-limit-label st)))
        (push (propertize
               (if (and (stringp lbl) (not (string-empty-p lbl)))
                   (format "lim:%d %s" nnus-summary-limit-depth lbl)
                 (format "lim:%d" nnus-summary-limit-depth))
               'face 'nnus-ui-warning)
              extras)))
    (when (and (stringp nnus-summary-sort-label)
               (not (string-empty-p nnus-summary-sort-label)))
      (push (format "sort:%s" nnus-summary-sort-label) extras))
    (when (eq nnus-summary-layout-mode 'flat)
      (push "flat" extras))
    (when (nnus-summary-s-ephemeral st)
      (push "ephemeral" extras))
    (when (and (nnus-summary-s-search-partial st)
               (> (nnus-summary-s-search-unindexed st) 0))
      (push (format "partial:%d" (nnus-summary-s-search-unindexed st))
            extras))
    (when (and (stringp nnus-summary-status)
               (not (string-empty-p nnus-summary-status)))
      (push (propertize nnus-summary-status 'face 'nnus-ui-info)
            extras))
    (let* ((extra-str
            (when extras
              (mapconcat #'identity (nreverse extras) " · ")))
           (stats
            (if (> nnus-summary-total 0)
                (format "%d/%d unread · %d/%d"
                        nnus-summary-unread nnus-summary-total
                        (1+ nnus-summary-anchor-index)
                        nnus-summary-total)
              "0/0")))
      (nnus-render-header-line
       action info extra-str stats (window-body-width)))))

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
    (concat (nnus-summary-core--fit-width text (max 24 (1- width)))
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
  (concat (nnus-summary-core--fit-width
           (or (widget-get widget :text) "")
           (max 24 (1- width)))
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
      (widget-put rw :rows nnus-summary-rows)
      (widget-put rw :guides (nnus-summary-s-guides st))
      (widget-put rw :start-index nnus-summary-start-index)
      (widget-put rw :syncing (and nnus-summary-sync-job t))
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
          (nnus-summary-core--paint-rows rbeg rend)))
      (buffer-disable-undo)
      (force-mode-line-update)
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
          (widget-put rw :rows nnus-summary-rows)
          (widget-put rw :guides (nnus-summary-s-guides st))
          (widget-put rw :start-index nnus-summary-start-index)
          (widget-put rw :syncing (and nnus-summary-sync-job t))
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
                  (nnus-summary-core--paint-rows rbeg rend)
                  (set-text-properties
                   fbeg fend
                   '(face nnus-header-status
                          read-only t front-sticky t))))))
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

;;;; Single-row optimistic in-place repaint (<= 2 ms GUI hot path)

(defun nnus-summary-repaint-row (rel-idx)
  "Repaint only row REL-IDX in place without rebuilding the viewport.
Returns non-nil on success, or nil if a full refresh is required."
  (let* ((st (nnus-summary-st))
         (rw (nnus-summary-s-rows-widget st))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (n (length nnus-summary-rows)))
    (when (and rbeg (>= rel-idx 0) (< rel-idx n))
      (let* ((row (aref nnus-summary-rows rel-idx))
             (aid (nnus-summary-row-aid row))
             (guides (nnus-summary-s-guides st))
             (guide (if (< rel-idx (length guides))
                        (aref guides rel-idx)
                      ""))
             (gidx (+ nnus-summary-start-index rel-idx))
             (win (get-buffer-window (current-buffer) t))
             (w (if (window-live-p win)
                    (max 48 (1- (window-body-width win)))
                  80))
             (m (nnus-summary-core--column-metrics w)))
        (save-excursion
          (goto-char rbeg)
          (forward-line rel-idx)
          (let ((p0 (point))
                (lend (line-end-position)))
            (when (eql (get-text-property p0 'nnus-aid) aid)
              (let* ((inhibit-read-only t)
                     (inhibit-modification-hooks t)
                     (buffer-undo-list t)
                     (res (nnus-summary-core--format-row
                           row guide gidx m (floor (float-time)) 0))
                     (line (car res))
                     (sp (cdr res))
                     (line-body (substring line 0 (1- (length line))))
                     (old-end (and (markerp r-to)
                                   (marker-position r-to)))
                     (delta (- (length line-body) (- lend p0))))
                (delete-region p0 lend)
                (goto-char p0)
                (insert line-body)
                (when (and old-end (/= delta 0))
                  (set-marker r-to (+ old-end delta)))
                (nnus-summary-core--paint-one-span p0 sp))
              t)))))))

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
                 (nnus-summary-core--fit-width
                  nnus-summary-search-query 32))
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
                (set-window-point win (point)))))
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

(defun nnus-summary-apply-local-mflags (aids fn)
  "Apply FN to `mflags' of rows matching AIDS and repaint visible rows.
AIDS is a vector or list of `aid' integers, or `all' for every row."
  (let ((aid-table
         (unless (eq aids 'all)
           (let ((ht (make-hash-table :test 'eql)))
             (seq-doseq (a aids)
               (puthash a t ht))
             ht)))
        (dirty-rels nil))
    ;; Update cached slices.
    (dolist (slice (nnus-summary-s-window-cache (nnus-summary-st)))
      (let ((srows (plist-get slice :rows)))
        (dotimes (i (length srows))
          (let* ((r (aref srows i))
                 (a (nnus-summary-row-aid r)))
            (when (or (eq aids 'all) (gethash a aid-table))
              (aset r 3 (funcall fn (aref r 3))))))))
    ;; Update currently rendered rows and collect dirty indices.
    (dotimes (i (length nnus-summary-rows))
      (let* ((r (aref nnus-summary-rows i))
             (a (nnus-summary-row-aid r)))
        (when (or (eq aids 'all) (gethash a aid-table))
          (aset r 3 (funcall fn (aref r 3)))
          (push i dirty-rels))))
    (cond
     ((null dirty-rels) nil)
     ((<= (length dirty-rels) 8)
      (let ((ok t))
        (dolist (rel dirty-rels)
          (unless (nnus-summary-repaint-row rel)
            (setq ok nil)))
        (unless ok
          (unless (nnus-summary-refresh-viewport-in-place)
            (nnus-summary-refresh-buffer (current-buffer))))))
     (t
      (unless (nnus-summary-refresh-viewport-in-place)
        (nnus-summary-refresh-buffer (current-buffer)))
      (nnus-summary-goto-index
       nnus-summary-anchor-index)))))

(defun nnus-summary-refresh-visible ()
  "Clear local window cache and redraw current viewport from `nnusd'."
  (setf (nnus-summary-s-window-cache (nnus-summary-st)) nil)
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

;;;; Row inspection and point placement

(defun nnus-summary-aid-at-point ()
  "Return the `aid' on the current Summary line, or nil."
  (get-text-property (line-beginning-position) 'nnus-aid))

(defun nnus-summary-index-at-point ()
  "Return the zero-based global snapshot index at point, or nil."
  (get-text-property (line-beginning-position) 'nnus-index))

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
Returns non-nil if TARGET-INDEX is currently rendered."
  (let* ((n (length nnus-summary-rows))
         (start nnus-summary-start-index))
    (when (and (> n 0)
               (>= target-index start)
               (< target-index (+ start n)))
      (let ((first (nnus-summary-first-row-pos))
            (rel (- target-index start)))
        (when first
          (goto-char first)
          (forward-line rel)
          (beginning-of-line)
          (let ((aid (nnus-summary-aid-at-point)))
            (when aid
              (setq nnus-summary-anchor-aid aid
                    nnus-summary-anchor-index target-index))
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
      (nnus-summary-goto-index
       nnus-summary-anchor-index)))

;;;; Article selection, reading, navigation, and cross-article search

(defun nnus-summary-row-at-point ()
  "Return the rendered positional row vector at point, or nil."
  (let* ((idx (nnus-summary-index-at-point))
         (rel (and idx (- idx nnus-summary-start-index))))
    (when (and rel (>= rel 0) (< rel (length nnus-summary-rows)))
      (aref nnus-summary-rows rel))))

;;;; 3-window local prefetch cache and `snap_expired' retry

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

(defun nnus-summary--cache-find (snap start end)
  "Return a cached slice for SNAP covering `[START, END)', or nil."
  (seq-find
   (lambda (c)
     (and (eql (plist-get c :snap) snap)
          (<= (plist-get c :start) start)
          (>= (plist-get c :end) end)))
   (nnus-summary-s-window-cache (nnus-summary-st))))

(defun nnus-summary-apply-slice
    (slice view-start page-h target-index)
  "Render `[VIEW-START, VIEW-START + PAGE-H)' from SLICE at TARGET-INDEX."
  (let* ((total (plist-get slice :total))
         (s-start (plist-get slice :start))
         (s-rows (plist-get slice :rows))
         (s-guides (plist-get slice :guides))
         (s-origins (plist-get slice :origins))
         (s-len (length s-rows))
         (max-start (max 0 (- total page-h)))
         (clamped-start (max s-start (min view-start max-start)))
         (rel-beg (max 0 (- clamped-start s-start)))
         (rel-end (min s-len (+ rel-beg page-h)))
         (vis-rows (cl-subseq s-rows rel-beg rel-end))
         (vis-guides (if (>= (length s-guides) rel-end)
                         (cl-subseq s-guides rel-beg rel-end)
                       (make-vector (length vis-rows) "")))
         (vis-origins
          (when (and (vectorp s-origins)
                     (>= (length s-origins) rel-end))
            (cl-subseq s-origins rel-beg rel-end)))
         (vis-n (length vis-rows))
         (clamped-target
          (if (> vis-n 0)
              (max clamped-start
                   (min target-index (+ clamped-start vis-n -1)))
            0)))
    (setf nnus-summary-total total
          nnus-summary-start-index clamped-start
          nnus-summary-rows vis-rows
          (nnus-summary-s-guides (nnus-summary-st)) vis-guides
          nnus-summary-origins vis-origins
          (nnus-summary-s-last-page-h (nnus-summary-st)) page-h
          nnus-summary-anchor-index clamped-target
          nnus-summary-anchor-aid
          (when (> vis-n 0)
            (nnus-summary-row-aid
             (aref vis-rows (- clamped-target clamped-start)))))
    (unless (nnus-summary-refresh-viewport-in-place)
      (nnus-summary-refresh-buffer (current-buffer)))
    (nnus-summary-goto-index clamped-target)))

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
                     (nnus-summary-s-window-cache (nnus-summary-st)) nil)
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
                        :origins origins)))
      (setq nnus-summary-snap snap
            nnus-summary-total total)
      (nnus-summary--cache-put slice)
      slice)))

(defun nnus-summary-show-index (target-index &optional screen-row)
  "Display global TARGET-INDEX, placing it near SCREEN-ROW when given."
  (let* ((total nnus-summary-total)
         (page-h (nnus-summary-page-height)))
    (if (<= total 0)
        (progn
          (setf nnus-summary-rows []
                (nnus-summary-s-guides (nnus-summary-st)) []
                nnus-summary-origins nil
                nnus-summary-start-index 0
                nnus-summary-anchor-index 0
                nnus-summary-anchor-aid nil)
          (nnus-summary-refresh-buffer (current-buffer)))
      (let* ((clamped (max 0 (min (1- total) target-index)))
             (max-start (max 0 (- total page-h)))
             (desired-start
              (if screen-row
                  (max 0 (min max-start (- clamped screen-row)))
                (cond
                 ((< clamped nnus-summary-start-index) clamped)
                 ((>= clamped (+ nnus-summary-start-index page-h))
                  (max 0 (- clamped (1- page-h))))
                 (t nnus-summary-start-index))))
             (desired-end (min total (+ desired-start page-h)))
             (cached (nnus-summary--cache-find
                      nnus-summary-snap desired-start desired-end)))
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
  (let* ((anchor (or anchor-override nnus-summary-anchor-aid))
         (prev-idx nnus-summary-anchor-index)
         (screen-row
          (and keep-screen-row
               (max 0 (- nnus-summary-anchor-index
                         nnus-summary-start-index))))
         (page-h (nnus-summary-page-height)))
    (setf nnus-summary-snap next-snap
          nnus-summary-snap-next nil
          nnus-summary-pending-new 0
          (nnus-summary-s-window-cache (nnus-summary-st)) nil)
    (unless in-place
      (setf (nnus-summary-s-rows-widget (nnus-summary-st)) nil
            (nnus-summary-s-footer-widget (nnus-summary-st)) nil))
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
                    (max 0 (- idx (/ page-h 4))))))
      (nnus-summary-apply-slice slice start page-h idx)
      (when in-place
        (unless (nnus-summary-repaint-header)
          (nnus-summary-refresh-buffer (current-buffer)))))))

;;;; Resize debounce and daemon event handling

(defun nnus-summary-on-resize (&optional _frame)
  "Debounced handler for Summary window height changes."
  (when (timerp (nnus-summary-s-resize-timer (nnus-summary-st)))
    (cancel-timer (nnus-summary-s-resize-timer (nnus-summary-st))))
  (let ((buf (current-buffer)))
    (setf (nnus-summary-s-resize-timer (nnus-summary-st))
          (run-at-time
           0.05 nil
           (lambda ()
             (when (buffer-live-p buf)
               (with-current-buffer buf
                 (setf (nnus-summary-s-resize-timer (nnus-summary-st)) nil)
                 (when (and nnus-summary-view
                            (> nnus-summary-total 0))
                   (let* ((win (get-buffer-window buf t))
                          (w (and (window-live-p win)
                                  (max 0 (1- (window-body-width win)))))
                          (page-h (nnus-summary-page-height)))
                     (when (or (not (eql page-h
                                         (nnus-summary-s-last-page-h (nnus-summary-st))))
                               (not (and (boundp 'textui--last-width)
                                         (eql w textui--last-width))))
                       (let ((row (max 0 (- nnus-summary-anchor-index
                                            nnus-summary-start-index))))
                         (nnus-summary-show-index
                          nnus-summary-anchor-index row))))))))))))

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
  (when (and nnus-summary-view (not (nnus-summary-s-closed (nnus-summary-st))))
    (let ((vh nnus-summary-view)
          (do-merge (and merge-seen (not (nnus-summary-s-ephemeral (nnus-summary-st))))))
      (setf (nnus-summary-s-closed (nnus-summary-st)) t
            nnus-summary-view nil)
      (if (> (gethash vh nnus-summary--pending-view-ops 0) 0)
          (puthash vh (if do-merge t :false)
                   nnus-summary--deferred-view-close)
        (when (nnus-ipc-connected-p)
          (ignore-errors
            (nnus-ipc-call
             "view.close"
             (list :view vh
                   :merge_seen (if do-merge t :false)))))))))

;;;; Interactive virtual line motion (honoring `nnus-summary-scroll-margin')

(defun nnus-summary-next-line (&optional n)
  "Move down N articles in `*nnus-summary*', fetching slices as needed.
When `nnus-summary-scroll-margin' is positive, scrolls the viewport
before point reaches the top or bottom edge whenever more articles
exist outside the current slice."
  (interactive "p")
  (when (> nnus-summary-total 0)
    (let* ((step (or n 1))
           (cur (or (nnus-summary-index-at-point)
                    nnus-summary-anchor-index))
           (target (max 0 (min (1- nnus-summary-total)
                               (+ cur step))))
           (page-h (nnus-summary-page-height))
           (margin (min (max 0 nnus-summary-scroll-margin)
                        (/ (max 0 (1- page-h)) 2)))
           (win-end (+ nnus-summary-start-index
                       (length nnus-summary-rows))))
      (cond
       ((and (> step 0)
             (> margin 0)
             (< win-end nnus-summary-total)
             (>= target (- win-end margin)))
        (nnus-summary-show-index target (max 0 (- page-h 1 margin))))
       ((and (< step 0)
             (> margin 0)
             (> nnus-summary-start-index 0)
             (< target (+ nnus-summary-start-index margin)))
        (nnus-summary-show-index target margin))
       ((nnus-summary-goto-index target)
        (when nnus-ui-use-header-line
          (force-mode-line-update)))
       (t
        (nnus-summary-show-index target))))))

(defun nnus-summary-previous-line (&optional n)
  "Move up N articles in `*nnus-summary*', fetching slices as needed."
  (interactive "p")
  (nnus-summary-next-line (- (or n 1))))

;;;; Point-only unread and subject navigation (`M-n', `M-p', `G g')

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
               idx (/ (nnus-summary-page-height) 3)))
            aid)
        (unless quiet
          (message "No more %s articles" pred))
        nil))))

;;;; Marking, Process/Prefix (`#`), and Catch-up commands

(defun nnus-summary-region-aids (beg end)
  "Return `[START-AID END-AID]' for Summary region BEG..END, or nil."
  (save-excursion
    (let ((lo (min beg end))
          (hi (max beg end))
          (a1 nil)
          (a2 nil))
      (goto-char lo)
      (beginning-of-line)
      (setq a1 (nnus-summary-aid-at-point))
      (unless a1
        (when-let* ((first (nnus-summary-first-row-pos)))
          (when (<= first hi)
            (goto-char first)
            (setq a1 (nnus-summary-aid-at-point)))))
      (goto-char hi)
      (when (and (> hi lo) (bolp))
        (forward-line -1))
      (beginning-of-line)
      (setq a2 (nnus-summary-aid-at-point))
      (unless a2
        (let ((n (length nnus-summary-rows)))
          (when (> n 0)
            (setq a2 (nnus-summary-row-aid
                      (aref nnus-summary-rows (1- n)))))))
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
          ;; Process marks were consumed onto stack: drop `#` bits too.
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
        (nnus-summary-goto-index
         nnus-summary-anchor-index))
      (when (/= prev-pcount nnus-summary-process-count)
        (nnus-summary-repaint-footer))
      res)))

;;;; Process/Prefix (`#`, `M P *`, `T #`, `M-&`, `&`)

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
                  (eql seq (nnus-summary-s-view-op-seq (nnus-summary-st buf))))
         (with-current-buffer buf
           (setq nnus-summary-status nil)
           (funcall on-ok res))))
     (lambda (err)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary-view buf))
                  (eql seq (nnus-summary-s-view-op-seq (nnus-summary-st buf))))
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
