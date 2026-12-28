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

;; Daemon-backed anchored virtual scrolling Summary view
;; (`*nnus-summary*') rendered through `yibie/textui' without ever
;; loading full newsgroup histories into Emacs memory.  Uses fixed
;; display-column `(space :align-to COL)' spacers (no
;; `string-pixel-width' on scroll) and keeps viewport anchors stable
;; when background sync emits `view.grew'.

;;; Code:

(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'mail-extr)
(require 'nnus-category)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'time-date)
(require 'wid-edit)

(declare-function nnus-article-display "nnus-article"
                  (summary-buf aid &rest args))
(declare-function nnus-article-close "nnus-article" ())
(declare-function nnus-article-collect-urls "nnus-article" ())
(declare-function nnus-article--refresh-buffer "nnus-article"
                  (&optional buffer preserve-pos))
(declare-function nnus-article-install-delegation "nnus-article" ())
(declare-function nnus-article--apply-caesar "nnus-article"
                  (&optional arg))
(declare-function nnus-article--toggle-wash-bool "nnus-article"
                  (key label &optional arg))
(declare-function nnus-article--apply-headers-mode "nnus-article"
                  (mode))
(declare-function nnus-article--wash-context "nnus-article" ())
(declare-function nnus-article--redisplay-washed "nnus-article"
                  (ctx &optional preserve-pos))
(declare-function nnus-article--reply-bytes "nnus-article" (reply))
(declare-function nnus-article--pipe-bytes-to-command "nnus-article"
                  (bytes command &optional out))
(declare-function nnus-article--default-part-filename "nnus-article"
                  (aid part))
(declare-function nnus-article--sync-saved-mark "nnus-article"
                  (sum aid res))
(declare-function nnus-article--read-charset "nnus-article"
                  (prompt))
(defvar nnus-article-verbose-headers)
(defvar nnus-article-save-directory)
(defvar nnus-article--buttonize-body)
(defvar nnus-article--mime-buttons-all)
(defvar nnus-article--wash)

(eval-and-compile
  (dolist (fn '(nnus-article-remove-leading-whitespace
                nnus-article-strip-trailing-space
                nnus-article-strip-leading-space
                nnus-article-strip-all-blank-lines
                nnus-article-strip-blank-lines
                nnus-article-strip-multiple-blank-lines
                nnus-article-strip-leading-blank-lines
                nnus-article-remove-trailing-blank-lines
                nnus-article-date-user
                nnus-article-date-iso8601
                nnus-article-date-original
                nnus-article-date-lapsed
                nnus-article-date-english
                nnus-article-date-local
                nnus-article-date-ut
                nnus-article-view-all-parts
                nnus-article-buttonize-attachments-in-header
                nnus-article-decode-charset
                nnus-article-decode-mime-words
                nnus-article-toggle-fonts
                nnus-article-show-images
                nnus-article-remove-images
                nnus-article-emojize-symbols
                nnus-article-fold-newsgroups
                nnus-article-unfold-headers
                nnus-article-fold-headers
                nnus-article-highlight-signature
                nnus-article-highlight-citation
                nnus-article-highlight-headers
                nnus-article-highlight
                nnus-article-hide-citation-maybe
                nnus-article-hide-pem
                nnus-article-strip-banner
                nnus-article-hide-list-identifiers
                nnus-article-hide-citation-in-followups
                nnus-article-hide-citation
                nnus-article-hide-signature
                nnus-article-hide-boring-headers
                nnus-article-hide-headers
                nnus-article-hide
                nnus-article-outlook-deuglify
                nnus-article-outlook-rearrange-citation
                nnus-article-outlook-repair-attribution
                nnus-article-outlook-unwrap-lines
                nnus-article-treat-non-ascii
                nnus-article-treat-smartquotes
                nnus-article-strip-headers-in-body
                nnus-article-wash-html
                nnus-article-treat-ansi-sequences
                nnus-article-decode-hz
                nnus-article-de-base64-unreadable
                nnus-article-de-quoted-unreadable
                nnus-article-remove-cr
                nnus-article-capitalize-sentences
                nnus-article-toggle-truncate-lines
                nnus-article-fill-long-lines
                nnus-article-fill-cited-article
                nnus-article-emphasize
                nnus-article-treat-overstrike
                nnus-article-add-buttons-to-head
                nnus-article-add-buttons
                nnus-article-view-part
                nnus-article-jump-to-part
                nnus-article-save-part
                nnus-article-save-part-and-strip
                nnus-article-copy-part
                nnus-article-inline-part
                nnus-article-view-part-externally
                nnus-article-view-part-as-type
                nnus-article-view-part-as-charset
                nnus-article-pipe-part
                nnus-article-browse-html-article))
    (unless (fboundp fn)
      (autoload fn "nnus-article" nil t))))
(declare-function nnus-bug "nnus-group" ())
(declare-function nnus-info-find-node "nnus-group" ())
(declare-function nnus-version "nnus" ())
(declare-function nnus-group-next-unread-group "nnus-group"
                  (&optional n))
(declare-function nnus-group-prev-unread-group "nnus-group"
                  (&optional n))
(declare-function nnus-group-select-group "nnus-group"
                  (&optional all))
(declare-function nnus-group-read-group "nnus-group"
                  (&optional all no-article))
(declare-function nnus-group--reload-from-daemon "nnus-group" ())

(defcustom nnus-large-newsgroup 200
  "Article count threshold above which entering a group prompts.
When an integer and the candidate article count exceeds this value,
prompt for how many articles to fetch, matching classic newsreader
defaults.  Set to nil to open without prompting."
  :type '(choice (const :tag "Never prompt" nil)
                 integer)
  :group 'nnus)

(defcustom nnus-large-ephemeral-newsgroup 200
  "Article count threshold for prompting on ephemeral group entry.
Set to nil to open ephemeral groups without prompting."
  :type '(choice (const :tag "Never prompt" nil)
                 integer)
  :group 'nnus)

(defcustom nnus-summary-default-mode 'threaded
  "Default thread display layout when opening `*nnus-summary*'."
  :type '(choice (const :tag "Threaded" threaded)
                 (const :tag "Flat" flat))
  :group 'nnus)

(defcustom nnus-summary-default-sort 'activity
  "Default sort order when opening `*nnus-summary*'."
  :type '(choice (const :tag "Most recent activity" activity)
                 (const :tag "Date" date)
                 (const :tag "Article number" artnum))
  :group 'nnus)

(defcustom nnus-summary-date-format "%Y-%m-%d"
  "Format string passed to `format-time-string' for Summary dates."
  :type 'string
  :group 'nnus)

(defcustom nnus-summary-goto-unread t
  "Controls unread stepping after marking articles read or expirable.
When t, advance to the next unread article.  When `never' or nil,
move to the immediately adjacent row instead."
  :type '(choice (const :tag "Advance to next unread" t)
                 (const :tag "Never skip read articles" never)
                 (const :tag "Adjacent row" nil))
  :group 'nnus)

(defcustom nnus-interactive-catchup t
  "When non-nil, ask confirmation before catching up a whole group."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-process-mark-toggle nil
  "When non-nil, `#` toggles an existing process mark off."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-auto-select-first t
  "When non-nil, entering a group with `SPC' opens the first unread."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-auto-select-next t
  "When non-nil, `SPC' at the end of an article selects the next unread."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-paging-select-next t
  "When non-nil, paging past the end of an article moves to the next."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-summary-stop-at-end-of-message nil
  "When non-nil, `SPC' stops at end of message instead of advancing."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-default-article-saver #'nnus-summary-save-article-mail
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
  :group 'nnus)

(defcustom nnus-summary-pipe-output-default-command nil
  "Default shell command used by `nnus-summary-pipe-output' (`|').
When nil, prompt interactively for the command."
  :type '(choice (const :tag "Prompt each time" nil)
                 string)
  :group 'nnus)

(defcustom nnus-refer-thread-limit 500
  "Maximum number of articles fetched by `nnus-summary-refer-thread'.
Set to t for no practical limit."
  :type '(choice (const :tag "Unlimited" t)
                 integer)
  :group 'nnus)

(defcustom nnus-refer-thread-use-search nil
  "When non-nil, `A T' includes thread replies across the server.
A non-numeric prefix argument (`C-u A T') toggles this choice for
the current invocation."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-summary-extra-headers '("To" "Cc" "Keywords")
  "List of extra header names offered by completion for `/ x' and sort."
  :type '(repeat string)
  :group 'nnus)

(defcustom nnus-thread-hide-killed t
  "When non-nil, `T k' hides killed or expirable subthreads."
  :type 'boolean
  :group 'nnus)

(defvar-local nnus-summary-display-predicate nil
  "Optional buffer-local display predicate overriding group params.
Used by `nnus-summary-limit-to-display-predicate' (`/ p') when
non-nil.  Accepts strings (`\"all\"', `\"default\"', `\"unread\"',
`\"ticked\"', etc.), integers, or combinator vectors such as
`[\"or\" \"ticked\" \"replied\"]'.")

(defvar nnus-article-buffer-name)
(defvar nnus-article-display-buttonized)
(defvar nnus-article--headers-mode)
(defvar nnus-article--aid)
(defvar nnus-article--status)

(defvar nnus-summary-buffer-name "*nnus-summary*"
  "Name of the nnus Summary buffer.")

(defvar nnus-summary--cache-limit 3
  "Maximum number of prefetched window slices cached per buffer.")

;;;; Bitmask constants matching `nnus-thread' wire flags

(defvar nnus-summary--mflag-unread (ash 1 0))
(defvar nnus-summary--mflag-ticked (ash 1 1))
(defvar nnus-summary--mflag-dormant (ash 1 2))
(defvar nnus-summary--mflag-sparse (ash 1 3))
(defvar nnus-summary--mflag-persistent (ash 1 4))
(defvar nnus-summary--mflag-expirable (ash 1 5))
(defvar nnus-summary--mflag-replied (ash 1 6))
(defvar nnus-summary--mflag-forwarded (ash 1 7))
(defvar nnus-summary--mflag-saved (ash 1 8))
(defvar nnus-summary--mflag-unseen (ash 1 9))
(defvar nnus-summary--mflag-processable (ash 1 10))
(defvar nnus-summary--mflag-killed (ash 1 11))
(defvar nnus-summary--mflag-downloadable (ash 1 12))
(defvar nnus-summary--mflag-fetched (ash 1 13))

(defvar nnus-summary--tflag-collapsed (ash 1 10))

;;;; Buffer-local Summary view state

(defvar-local nnus-summary--view nil
  "Active daemon view handle (`VHANDLE') for this buffer.")

(defvar-local nnus-summary--snap 0
  "Currently displayed snapshot version number.")

(defvar-local nnus-summary--snap-next nil
  "Newer snapshot version announced by `view.grew', or nil.")

(defvar-local nnus-summary--open-seq 0
  "Monotonic sequence discarding stale async `view.open' replies.")

(defvar-local nnus-summary--search-seq 0
  "Monotonic sequence cancelling in-flight async article searches.")

(defvar-local nnus-summary--pending-new 0
  "Count of newly arrived articles waiting in `nnus-summary--snap-next'.")

(defvar-local nnus-summary--gid nil
  "Numeric `group_info.id' displayed by this Summary buffer.")

(defvar-local nnus-summary--group-name ""
  "Newsgroup name displayed by this Summary buffer.")

(defvar-local nnus-summary--server-name ""
  "Server name owning the group in this Summary buffer.")

(defvar-local nnus-summary--mode 'threaded
  "Active view layout symbol (`threaded' or `flat').")

(defvar-local nnus-summary--sort 'activity
  "Active view sort symbol (`activity', `date', or `artnum').")

(defvar-local nnus-summary--all nil
  "Non-nil when already-read articles are included in the view.")

(defvar-local nnus-summary--last nil
  "Optional signed article count limit for this view.")

(defvar-local nnus-summary--ephemeral nil
  "Non-nil when this Summary view is ephemeral (never writes `seen').")

(defvar-local nnus-summary--return-to 'group
  "Source buffer role (`group', `browse', or `server') restored on exit.")

(defvar-local nnus-summary--search-query nil
  "Active search query string for search views, or nil.")

(defvar-local nnus-summary--search-scope nil
  "Active search scope wire value for search views, or nil.")

(defvar-local nnus-summary--search-partial nil
  "Non-nil when the current search view returned partial results.")

(defvar-local nnus-summary--search-unindexed 0
  "Count of unindexed articles reported for the active search view.")

(defvar-local nnus-summary--origins nil
  "Vector of `[GID GROUP ARTNUM]' origins aligned with displayed rows.")

(defvar-local nnus-summary--total 0
  "Total visible rows in the active snapshot.")

(defvar-local nnus-summary--unread 0
  "Unread row count reported for this view.")

(defvar-local nnus-summary--unseen 0
  "Unseen row count reported for this view.")

(defvar-local nnus-summary--sync-job nil
  "Active background sync job ID for this view, or nil.")

(defvar-local nnus-summary--refer-pending nil
  "In-flight asynchronous `article.refer' request plist, or nil.")

(defvar-local nnus-summary--status nil
  "Short header status badge text, or nil.")

(defvar-local nnus-summary--rows []
  "Vector of positional row tuples currently rendered on screen.")

(defvar-local nnus-summary--guides []
  "Vector of tree-drawing prefixes aligned with `nnus-summary--rows'.")

(defvar-local nnus-summary--start-index 0
  "Zero-based global snapshot index of `nnus-summary--rows[0]'.")

(defvar-local nnus-summary--anchor-aid nil
  "Global article ID (`aid') of the current anchor row.")

(defvar-local nnus-summary--anchor-index 0
  "Zero-based global snapshot index of the current anchor row.")

(defvar-local nnus-summary--window-cache nil
  "MRU list of up to 3 cached window slices for zero-RPC scrolling.")

(defvar-local nnus-summary--pending-spans nil
  "Span descriptors computed by `:textui-layout' for `:textui-attach'.")

(defvar-local nnus-summary--metrics-width nil
  "Window width used to build `nnus-summary--metrics'.")

(defvar-local nnus-summary--metrics nil
  "Cached column widths and `(space :align-to COL)' display specs.")

(defvar-local nnus-summary--resize-timer nil
  "Debounced timer reacting to Summary window height changes.")

(defvar-local nnus-summary--expanded-config nil
  "Saved window configuration toggled by `nnus-summary-expand-window'.")

(defvar-local nnus-summary--symbolic-arg nil
  "Active symbolic prefix character read by `M-i'.")

(defvar-local nnus-summary--header-widget nil
  "Live `nnus-summary-header' block widget for fast in-place updates.")

(defvar-local nnus-summary--rows-widget nil
  "Live `nnus-summary-rows' block widget for fast in-place viewport updates.")

(defvar-local nnus-summary--footer-widget nil
  "Live `nnus-summary-footer' block widget for fast in-place footer updates.")

(defvar-local nnus-summary--last-page-h nil
  "Last visible row height used to render `*nnus-summary*'.")

(defvar-local nnus-summary--include-ticked nil
  "Non-nil when `Y t' has pulled all ticked articles into this view.")

(defvar-local nnus-summary--include-dormant nil
  "Non-nil when `Y d' has pulled all dormant articles into this view.")

(defvar-local nnus-summary--process-count 0
  "Count of session-local `#` process-marked articles in this view.")

(defvar-local nnus-summary--limit-depth 0
  "Active daemon limit stack depth (`0' when unlimited).")

(defvar-local nnus-summary--limit-label ""
  "Short description of the active top limit frame, or empty.")

(defvar-local nnus-summary--sort-label ""
  "Short description of the active Summary sort order, or empty.")

(defvar-local nnus-summary--current-article nil
  "Global `aid' of the article currently selected for reading, or nil.")

(defvar-local nnus-summary--article-history nil
  "Stack of previously selected article `aid's (most recent first).")

(defvar-local nnus-summary--last-search-regexp nil
  "Most recent regexp used for cross-article Summary search.")

(defconst nnus-summary--async-view-threshold 5000
  "Row count above which view limit/thread/sort RPCs run asynchronously.")

(defvar-local nnus-summary--view-op-seq 0
  "Monotonic token discarding stale async limit/thread/sort replies.")

(defvar-local nnus-summary--closed nil
  "Non-nil once `view.close' has been sent for this buffer.")

;;;; Row accessors (SUMMARY_COLS positional tuple)

(defsubst nnus-summary--row-aid (row)
  "Return `aid' from Summary positional ROW."
  (aref row 0))

(defsubst nnus-summary--row-depth (row)
  "Return thread depth from Summary positional ROW."
  (aref row 1))

(defsubst nnus-summary--row-tflags (row)
  "Return packed `tflags' from Summary positional ROW."
  (aref row 2))

(defsubst nnus-summary--row-mflags (row)
  "Return `mflags' bitmask from Summary positional ROW."
  (aref row 3))

(defsubst nnus-summary--row-date (row)
  "Return Unix timestamp from Summary positional ROW."
  (aref row 4))

(defsubst nnus-summary--row-lines (row)
  "Return line count from Summary positional ROW."
  (aref row 5))

(defsubst nnus-summary--row-author (row)
  "Return author string from Summary positional ROW."
  (aref row 6))

(defsubst nnus-summary--row-subject (row)
  "Return subject string from Summary positional ROW."
  (aref row 7))

(defsubst nnus-summary--row-score (row)
  "Return numeric score from Summary positional ROW."
  (aref row 8))

;;;; Gnus-aligned article count prompting

(defun nnus-summary-resolve-selection
    (group-name unread ticked total &optional all-arg ephemeral-p)
  "Determine `view.open' `:all' and `:last' selection for GROUP-NAME.
UNREAD, TICKED, and TOTAL are the local group counts.  ALL-ARG is
the raw prefix argument (nil, non-numeric `C-u', or integer `N'
where positive selects the N latest and negative selects the N
oldest).  EPHEMERAL-P selects `nnus-large-ephemeral-newsgroup'.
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
                nnus-large-ephemeral-newsgroup
              nnus-large-newsgroup)))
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

;;;; Column formatting (no `string-pixel-width' on hot path)

(defun nnus-summary--sanitize (str)
  "Replace control characters in STR with single spaces."
  (if (and (stringp str)
           (string-match-p "[\000-\037\177]" str))
      (replace-regexp-in-string "[\000-\037\177]+" " " str)
    (or str "")))

(defun nnus-summary--fit-width (str max-width)
  "Truncate STR to MAX-WIDTH display columns using fast ASCII path."
  (let ((clean (nnus-summary--sanitize str)))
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

(defvar nnus-summary--plist-date
  '(face nnus-summary-date read-only t front-sticky t)
  "Shared text property list for Summary date cells.")

(defvar nnus-summary--plist-lines
  '(face nnus-summary-lines read-only t front-sticky t)
  "Shared text property list for Summary line-count cells.")

(defvar nnus-summary--plist-author
  '(face nnus-summary-author read-only t front-sticky t)
  "Shared text property list for Summary author cells.")

(defvar nnus-summary--plist-tree
  '(face nnus-summary-tree read-only t front-sticky t)
  "Shared text property list for Summary thread guide prefixes.")

(defvar nnus-summary--plist-nl
  '(read-only t front-sticky t)
  "Shared text property list for Summary line terminators.")

(defvar nnus-summary--subject-plists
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
     read-only t front-sticky t))
  "Alist mapping Summary subject face symbols to shared property lists.")

(defvar nnus-summary--mark-plists
  '((nnus-summary-mark
     face nnus-summary-mark read-only t front-sticky t)
    (nnus-summary-sparse
     face nnus-summary-sparse read-only t front-sticky t)
    (nnus-summary-ticked
     face nnus-summary-ticked read-only t front-sticky t)
    (nnus-summary-persistent
     face nnus-summary-persistent read-only t front-sticky t))
  "Alist mapping Summary mark face symbols to shared property lists.")

(defun nnus-summary--column-metrics (width)
  "Return cached column metrics and `:align-to' display specs at WIDTH."
  (let ((w (max 48 (or width 80))))
    (unless (eql nnus-summary--metrics-width w)
      (let* ((date-col 4)
             (lines-col 15)
             (author-col 21)
             (author-w (if (>= w 84) 20 (max 12 (- (/ w 4) 2))))
             (subj-col (+ author-col author-w 1))
             (subj-w (max 16 (- w subj-col 1))))
        (setq nnus-summary--metrics-width w
              nnus-summary--metrics
              (list :width w
                    :p-date (list 'display `(space :align-to ,date-col)
                                  'read-only t 'front-sticky t)
                    :p-lines (list 'display `(space :align-to ,lines-col)
                                   'read-only t 'front-sticky t)
                    :p-author (list 'display
                                    `(space :align-to ,author-col)
                                    'read-only t 'front-sticky t)
                    :author-w author-w
                    :p-subj (list 'display `(space :align-to ,subj-col)
                                  'read-only t 'front-sticky t)
                    :subj-w subj-w))))
    nnus-summary--metrics))

(defun nnus-summary--mark-strings (mflags)
  "Return `(TEXT . FACE)' for the 3-character mark column of MFLAGS."
  (let* ((sparse (/= (logand mflags nnus-summary--mflag-sparse) 0))
         (ticked (/= (logand mflags nnus-summary--mflag-ticked) 0))
         (dormant (/= (logand mflags nnus-summary--mflag-dormant) 0))
         (unread (/= (logand mflags nnus-summary--mflag-unread) 0))
         (killed (/= (logand mflags nnus-summary--mflag-killed) 0))
         (exp (/= (logand mflags nnus-summary--mflag-expirable) 0))
         (unseen (/= (logand mflags nnus-summary--mflag-unseen) 0))
         (replied (/= (logand mflags nnus-summary--mflag-replied) 0))
         (forwarded
          (/= (logand mflags nnus-summary--mflag-forwarded) 0))
         (saved (/= (logand mflags nnus-summary--mflag-saved) 0))
         (persist
          (/= (logand mflags nnus-summary--mflag-persistent) 0))
         (downloadable
          (/= (logand mflags nnus-summary--mflag-downloadable) 0))
         (proc (/= (logand mflags nnus-summary--mflag-processable) 0))
         (c1 (cond
              (sparse "?")
              (ticked "!")
              (dormant "?")
              (exp "E")
              (killed "K")
              (unread " ")
              (t "O")))
         (c2 (cond
              (replied "A")
              (forwarded "F")
              (saved "S")
              (unseen ".")
              (t " ")))
         (c3 (cond
              (proc "#")
              (persist "*")
              (downloadable "%")
              (t " ")))
         (face (cond
                (sparse 'nnus-summary-sparse)
                (ticked 'nnus-summary-ticked)
                (persist 'nnus-summary-persistent)
                (t 'nnus-summary-mark))))
    (cons (concat c1 c2 c3) face)))

(defun nnus-summary--subject-face (mflags)
  "Return the primary semantic face for a Summary row's MFLAGS."
  (cond
   ((/= (logand mflags nnus-summary--mflag-sparse) 0)
    'nnus-summary-sparse)
   ((/= (logand mflags nnus-summary--mflag-ticked) 0)
    'nnus-summary-ticked)
   ((/= (logand mflags nnus-summary--mflag-dormant) 0)
    'nnus-summary-dormant)
   ((/= (logand mflags nnus-summary--mflag-killed) 0)
    'nnus-summary-killed)
   ((/= (logand mflags nnus-summary--mflag-unread) 0)
    'nnus-summary-unread)
   (t 'nnus-summary-read)))

(defvar nnus-summary--date-cache (make-hash-table :test 'eql)
  "Cache mapping UTC day numbers to formatted date strings.")

(defvar nnus-summary--date-cache-format nil
  "Format string currently stored in `nnus-summary--date-cache'.")

(defun nnus-summary--format-date (unix-secs)
  "Format UNIX-SECS as a fixed-width date string."
  (if (and (integerp unix-secs) (> unix-secs 0))
      (if (equal nnus-summary-date-format "%Y-%m-%d")
          (let ((day (/ unix-secs 86400)))
            (unless (equal nnus-summary--date-cache-format
                           nnus-summary-date-format)
              (clrhash nnus-summary--date-cache)
              (setq nnus-summary--date-cache-format
                    nnus-summary-date-format))
            (or (gethash day nnus-summary--date-cache)
                (puthash day
                         (format-time-string
                          "%Y-%m-%d" (seconds-to-time unix-secs) t)
                         nnus-summary--date-cache)))
        (format-time-string nnus-summary-date-format
                            (seconds-to-time unix-secs)))
    "---- -- --"))

(defun nnus-summary--format-author (raw)
  "Extract a readable short author name from RFC 5322 RAW From."
  (let ((s (string-trim (nnus-summary--sanitize raw))))
    (cond
     ((string-match "\\`\"?\\([^\"<]+?\\)\"?[ \t]*<[^>]+>\\'" s)
      (string-trim (match-string 1 s)))
     ((string-match "\\`<\\([^>]+\\)>\\'" s)
      (match-string 1 s))
     (t s))))

;;;; TextUI custom block widgets (`define-widget')

(defun nnus-summary--rows-layout (widget width)
  "Build plain text and span metadata for Summary rows WIDGET at WIDTH."
  (let* ((rows (widget-get widget :rows))
         (guides (widget-get widget :guides))
         (start-index (or (widget-get widget :start-index) 0))
         (syncing (widget-get widget :syncing))
         (n (length rows))
         (g-len (length guides)))
    (setq nnus-summary--pending-spans nil)
    (if (= n 0)
        (if syncing
            "  (syncing overviews in background...)\n"
          "  (no articles in view)\n")
      (let* ((m (nnus-summary--column-metrics width))
             (author-w (plist-get m :author-w))
             (subj-w (plist-get m :subj-w))
             (chunks (make-vector n nil))
             (spans (make-vector n nil))
             (offset 0))
        (dotimes (i n)
          (let* ((row (aref rows i))
                 (aid (nnus-summary--row-aid row))
                 (tflags (nnus-summary--row-tflags row))
                 (mflags (nnus-summary--row-mflags row))
                 (mk (nnus-summary--mark-strings mflags))
                 (mk-s (car mk))
                 (mk-face (cdr mk))
                 (date-s (nnus-summary--format-date
                          (nnus-summary--row-date row)))
                 (lines (nnus-summary--row-lines row))
                 (lines-s (if (> lines 0)
                              (format "%5d" lines)
                            "    -"))
                 (author-s (nnus-summary--fit-width
                            (nnus-summary--format-author
                             (nnus-summary--row-author row))
                            author-w))
                 (guide (if (< i g-len) (aref guides i) ""))
                 (collapsed
                  (/= (logand tflags nnus-summary--tflag-collapsed) 0))
                 (prefix (if collapsed
                             (concat guide "[+] ")
                           guide))
                 (prefix-w (string-width prefix))
                 (subj-s (nnus-summary--fit-width
                          (nnus-summary--row-subject row)
                          (max 8 (- subj-w prefix-w))))
                 (sface (nnus-summary--subject-face mflags))
                 (line (concat mk-s " " date-s " " lines-s " "
                               author-s " " prefix subj-s "\n"))
                 (p0 offset)
                 (p-sd (+ p0 (length mk-s)))
                 (p-date (1+ p-sd))
                 (p-sl (+ p-date (length date-s)))
                 (p-lines (1+ p-sl))
                 (p-sa (+ p-lines (length lines-s)))
                 (p-author (1+ p-sa))
                 (p-ss (+ p-author (length author-s)))
                 (p-pref (1+ p-ss))
                 (p-subj (+ p-pref (length prefix)))
                 (p-end (+ p0 (length line))))
            (aset chunks i line)
            (aset spans i
                  (vector p0 p-sd p-date p-sl p-lines p-sa p-author
                          p-ss p-pref p-subj p-end
                          aid (+ start-index i) mflags tflags
                          mk-face sface))
            (setq offset p-end)))
        (setq nnus-summary--pending-spans (cons m spans))
        (apply #'concat (append chunks nil))))))

(defun nnus-summary--paint-rows (from to)
  "Paint row faces, spacers, and metadata properties across FROM..TO."
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (if (null nnus-summary--pending-spans)
        (set-text-properties from to
                             '(face shadow read-only t front-sticky t))
      (let* ((m (car nnus-summary--pending-spans))
             (spans (cdr nnus-summary--pending-spans))
             (p-date-sp (plist-get m :p-date))
             (p-lines-sp (plist-get m :p-lines))
             (p-author-sp (plist-get m :p-author))
             (p-subj-sp (plist-get m :p-subj)))
        (dotimes (i (length spans))
          (let* ((sp (aref spans i))
                 (p0 (+ from (aref sp 0)))
                 (p-sd (+ from (aref sp 1)))
                 (p-date (+ from (aref sp 2)))
                 (p-sl (+ from (aref sp 3)))
                 (p-lines (+ from (aref sp 4)))
                 (p-sa (+ from (aref sp 5)))
                 (p-author (+ from (aref sp 6)))
                 (p-ss (+ from (aref sp 7)))
                 (p-pref (+ from (aref sp 8)))
                 (p-subj (+ from (aref sp 9)))
                 (p-end (+ from (aref sp 10)))
                 (aid (aref sp 11))
                 (gidx (aref sp 12))
                 (mflags (aref sp 13))
                 (tflags (aref sp 14))
                 (mk-face (aref sp 15))
                 (sface (aref sp 16))
                 (mk-pl (or (cdr (assq mk-face
                                       nnus-summary--mark-plists))
                            nnus-summary--plist-nl))
                 (sf-pl (or (cdr (assq sface
                                       nnus-summary--subject-plists))
                            nnus-summary--plist-nl)))
            (set-text-properties
             p0 (1+ p0)
             (list 'nnus-aid aid
                   'nnus-index gidx
                   'nnus-mflags mflags
                   'nnus-tflags tflags
                   'face mk-face
                   'read-only t
                   'front-sticky t))
            (when (< (1+ p0) p-sd)
              (set-text-properties (1+ p0) p-sd mk-pl))
            (set-text-properties p-sd p-date p-date-sp)
            (set-text-properties p-date p-sl nnus-summary--plist-date)
            (set-text-properties p-sl p-lines p-lines-sp)
            (set-text-properties
             p-lines p-sa nnus-summary--plist-lines)
            (set-text-properties p-sa p-author p-author-sp)
            (set-text-properties
             p-author p-ss nnus-summary--plist-author)
            (set-text-properties p-ss p-pref p-subj-sp)
            (when (< p-pref p-subj)
              (set-text-properties
               p-pref p-subj nnus-summary--plist-tree))
            (set-text-properties p-subj (1- p-end) sf-pl)
            (set-text-properties (1- p-end) p-end
                                 nnus-summary--plist-nl)))
        (setq nnus-summary--pending-spans nil)))))

(defun nnus-summary--rows-attach (widget from to)
  "Attach `nnus-summary-rows' WIDGET to FROM..TO and paint properties."
  (nnus-window-block-attach widget from to)
  (setq nnus-summary--rows-widget widget)
  (nnus-summary--paint-rows from to))

(define-widget 'nnus-summary-rows 'default
  "Top-level block widget rendering `*nnus-summary*' rows."
  :textui-layout #'nnus-summary--rows-layout
  :textui-attach #'nnus-summary--rows-attach)

;;;; TextUI frame layout

(defun nnus-summary--page-height ()
  "Return the number of article rows that fit in the Summary window."
  (let ((win (get-buffer-window (current-buffer) t)))
    (if (window-live-p win)
        (max 4 (- (window-body-height win) 2))
      20)))

(defun nnus-summary--header-layout (widget width)
  "Lay out the Summary header line for WIDGET at WIDTH without pixel wrap."
  (let* ((title (widget-get widget :title))
         (eph (widget-get widget :ephemeral))
         (pend (widget-get widget :pending))
         (stat (widget-get widget :status))
         (text (concat title eph pend stat)))
    (concat (nnus-summary--fit-width text (max 24 (1- width))) "\n")))

(defun nnus-summary--paint-header (widget from to)
  "Apply Summary header semantic faces for WIDGET across FROM..TO."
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

(defun nnus-summary--header-attach (widget from to)
  "Attach Summary header WIDGET to FROM..TO with semantic faces."
  (nnus-window-block-attach widget from to)
  (setq nnus-summary--header-widget widget)
  (nnus-summary--paint-header widget from to))

(define-widget 'nnus-summary-header 'default
  "Zero-pixel-measure single-line header block widget for Summary."
  :textui-layout #'nnus-summary--header-layout
  :textui-attach #'nnus-summary--header-attach)

(defun nnus-summary--footer-layout (widget width)
  "Lay out the Summary footer line for WIDGET at WIDTH without pixel wrap."
  (concat (nnus-summary--fit-width (or (widget-get widget :text) "")
                                   (max 24 (1- width)))
          "\n"))

(defun nnus-summary--footer-attach (widget from to)
  "Attach Summary footer WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (setq nnus-summary--footer-widget widget)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (set-text-properties
     from to '(face nnus-header-status read-only t front-sticky t))))

(defun nnus-summary--footer-string ()
  "Build the plain footer string showing current global position."
  (let* ((n (length nnus-summary--rows))
         (lo (if (> n 0) (1+ nnus-summary--start-index) 0))
         (hi (+ nnus-summary--start-index n))
         (proc (if (> nnus-summary--process-count 0)
                   (format "  #%d" nnus-summary--process-count)
                 ""))
         (lim (if (> nnus-summary--limit-depth 0)
                  (format "  lim:%d" nnus-summary--limit-depth)
                ""))
         (pos (if (> nnus-summary--total 0)
                  (format "%d-%d/%d (row %d)  snap %d%s%s"
                          lo hi nnus-summary--total
                          (1+ nnus-summary--anchor-index)
                          nnus-summary--snap proc lim)
                (format "0/0  snap %d%s%s"
                        nnus-summary--snap proc lim))))
    (format
     "%s   d/!/E/# mark  / limit  c catchup  M-n/M-p unread  q exit"
     pos)))

(defun nnus-summary--refresh-viewport-in-place ()
  "Update rows and footer blocks in place when window width is unchanged.
Returns non-nil if the fast path succeeded; nil requests full refresh."
  (let* ((rw nnus-summary--rows-widget)
         (fw nnus-summary--footer-widget)
         (win (get-buffer-window (current-buffer) t))
         (w (and (window-live-p win)
                 (max 0 (1- (window-body-width win)))))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (f-from (and fw (widget-get fw :from)))
         (f-to (and fw (widget-get fw :to)))
         (rbeg (and (markerp r-from)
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
    (when (and w
               (boundp 'textui--last-width)
               (eql w textui--last-width)
               rbeg rend-old fbeg-old fend-old
               (<= (point-min) rbeg)
               (<= rbeg rend-old)
               (<= rend-old fbeg-old)
               (<= fbeg-old fend-old)
               (<= fend-old (point-max)))
      (widget-put rw :rows nnus-summary--rows)
      (widget-put rw :guides nnus-summary--guides)
      (widget-put rw :start-index nnus-summary--start-index)
      (widget-put rw :syncing (and nnus-summary--sync-job t))
      (widget-put fw :text (nnus-summary--footer-string))
      (let* ((inhibit-read-only t)
             (inhibit-modification-hooks t)
             (buffer-undo-list t)
             (rows-text (nnus-summary--rows-layout rw w))
             (foot-text (nnus-summary--footer-layout fw w))
             (sep (if (> fbeg-old rend-old)
                      (buffer-substring rend-old fbeg-old)
                    "")))
        ;; Replace rows, any separator, and footer in a single
        ;; contiguous edit so adjacent `r-to' and `f-from' markers
        ;; never collide.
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
              (nnus-summary--paint-rows rbeg rend)
              (set-text-properties
               fbeg fend
               '(face nnus-header-status
                      read-only t front-sticky t))))))
      (buffer-disable-undo)
      t)))

(defun nnus-summary--refresh-buffer (&optional buffer)
  "Refresh BUFFER with `textui-refresh' while keeping undo disabled."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (buffer-disable-undo)
        (textui-refresh buf)
        (buffer-disable-undo)))))

;;;; Single-row optimistic in-place repaint (<= 2 ms GUI hot path)

(defun nnus-summary--repaint-row-in-place (rel-idx)
  "Repaint only row REL-IDX in place without rebuilding the viewport.
Returns non-nil on success, or nil if a full refresh is required."
  (let* ((rw nnus-summary--rows-widget)
         (r-from (and rw (widget-get rw :from)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (n (length nnus-summary--rows)))
    (when (and rbeg (>= rel-idx 0) (< rel-idx n))
      (let* ((row (aref nnus-summary--rows rel-idx))
             (aid (nnus-summary--row-aid row))
             (mflags (nnus-summary--row-mflags row))
             (tflags (nnus-summary--row-tflags row))
             (gidx (+ nnus-summary--start-index rel-idx))
             (mk (nnus-summary--mark-strings mflags))
             (mk-s (car mk))
             (mk-face (cdr mk))
             (mk-pl (or (cdr (assq mk-face
                                   nnus-summary--mark-plists))
                        nnus-summary--plist-nl))
             (sface (nnus-summary--subject-face mflags))
             (sf-pl (or (cdr (assq sface
                                   nnus-summary--subject-plists))
                        nnus-summary--plist-nl)))
        (save-excursion
          (goto-char rbeg)
          (forward-line rel-idx)
          (let ((p0 (point))
                (lend (line-end-position)))
            (when (and (<= (+ p0 3) lend)
                       (eql (get-text-property p0 'nnus-aid) aid))
              (let ((inhibit-read-only t)
                    (inhibit-modification-hooks t)
                    (buffer-undo-list t))
                (unless (equal (buffer-substring-no-properties
                                p0 (+ p0 3))
                               mk-s)
                  (delete-region p0 (+ p0 3))
                  (goto-char p0)
                  (insert mk-s))
                (set-text-properties
                 p0 (1+ p0)
                 (list 'nnus-aid aid
                       'nnus-index gidx
                       'nnus-mflags mflags
                       'nnus-tflags tflags
                       'face mk-face
                       'read-only t
                       'front-sticky t))
                (set-text-properties (1+ p0) (+ p0 3) mk-pl)
                (let ((sbeg (next-single-property-change
                             p0 'mouse-face nil lend)))
                  (when (and sbeg (< sbeg lend))
                    (set-text-properties sbeg lend sf-pl))))
              t)))))))

(defun nnus-summary--header-limit-badge ()
  "Return the header badge string for active limits, or empty."
  (if (> nnus-summary--limit-depth 0)
      (if (and (stringp nnus-summary--limit-label)
               (not (string-empty-p nnus-summary--limit-label)))
          (format "  [limit %d: %s]"
                  nnus-summary--limit-depth
                  nnus-summary--limit-label)
        (format "  [limit %d]" nnus-summary--limit-depth))
    ""))

(defun nnus-summary--header-badges ()
  "Return combined Summary header mode, search, sort, and limit badges."
  (concat
   (if nnus-plugged "" "  [UNPLUGGED]")
   (if (and (stringp nnus-summary--search-query)
            (not (string-empty-p nnus-summary--search-query)))
       (format "  [search: %s]"
               (nnus-summary--fit-width
                nnus-summary--search-query 32))
     "")
   (if (and nnus-summary--search-partial
            (> nnus-summary--search-unindexed 0))
       (format "  [partial: %d unindexed]"
               nnus-summary--search-unindexed)
     "")
   (if nnus-summary--ephemeral "  [ephemeral]" "")
   (if (eq nnus-summary--mode 'flat) "  [flat]" "")
   (if (and (stringp nnus-summary--sort-label)
            (not (string-empty-p nnus-summary--sort-label)))
       (format "  [sort: %s]" nnus-summary--sort-label)
     "")
   (nnus-summary--header-limit-badge)))

(defun nnus-summary--repaint-header-in-place ()
  "Repaint the single-line header in place after unread count changes."
  (let* ((hw nnus-summary--header-widget)
         (rw nnus-summary--rows-widget)
         (fw nnus-summary--footer-widget)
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
                            nnus-summary--group-name
                            nnus-summary--server-name
                            nnus-summary--unread
                            nnus-summary--total))
             (eph (nnus-summary--header-badges))
             (pend (if (> nnus-summary--pending-new 0)
                       (format "  +%d new (M-g)"
                               nnus-summary--pending-new)
                     ""))
             (stat (if (and nnus-summary--status
                            (not (string-empty-p
                                  nnus-summary--status)))
                       (format "  %s" nnus-summary--status)
                     "")))
        (widget-put hw :title title)
        (widget-put hw :ephemeral eph)
        (widget-put hw :pending pend)
        (widget-put hw :status stat)
        (let* ((inhibit-read-only t)
               (inhibit-modification-hooks t)
               (buffer-undo-list t)
               (old-pt (point))
               (new-text (nnus-summary--header-layout hw w))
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
              (nnus-summary--paint-header hw hbeg hend-new)
              (goto-char
               (if (>= old-pt hend-old)
                   (+ old-pt delta)
                 (min old-pt hend-new)))
              (set-window-point win (point)))))
        t))))

(defun nnus-summary--repaint-footer-in-place ()
  "Repaint the single-line footer in place without touching rows."
  (let* ((fw nnus-summary--footer-widget)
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
      (widget-put fw :text (nnus-summary--footer-string))
      (let* ((inhibit-read-only t)
             (inhibit-modification-hooks t)
             (buffer-undo-list t)
             (new-text (nnus-summary--footer-layout fw w))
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
      t)))

(defun nnus-summary--mflags-for-op (mflags op)
  "Return updated MFLAGS after applying mark OP string."
  (let ((primary (logior nnus-summary--mflag-ticked
                         nnus-summary--mflag-dormant
                         nnus-summary--mflag-expirable
                         nnus-summary--mflag-killed)))
    (pcase op
      ("read"
       (logand mflags (lognot (logior nnus-summary--mflag-unread
                                      primary))))
      ((or "unread" "clear")
       (logior (logand mflags (lognot primary))
               nnus-summary--mflag-unread))
      ("tick"
       (logior (logand mflags (lognot primary))
               nnus-summary--mflag-unread
               nnus-summary--mflag-ticked))
      ("untick"
       (logand mflags (lognot nnus-summary--mflag-ticked)))
      ("dormant"
       (logior (logand mflags (lognot primary))
               nnus-summary--mflag-unread
               nnus-summary--mflag-dormant))
      ("undormant"
       (logand mflags (lognot nnus-summary--mflag-dormant)))
      ("expirable"
       (logior (logand mflags
                       (lognot (logior nnus-summary--mflag-unread
                                       primary)))
               nnus-summary--mflag-expirable))
      ("unexpirable"
       (logand mflags (lognot nnus-summary--mflag-expirable)))
      ("killed"
       (logior (logand mflags
                       (lognot (logior nnus-summary--mflag-unread
                                       primary)))
               nnus-summary--mflag-killed))
      ("unkilled"
       (logand mflags (lognot nnus-summary--mflag-killed)))
      ("replied" (logior mflags nnus-summary--mflag-replied))
      ("unreplied"
       (logand mflags (lognot nnus-summary--mflag-replied)))
      ("forwarded" (logior mflags nnus-summary--mflag-forwarded))
      ("unforwarded"
       (logand mflags (lognot nnus-summary--mflag-forwarded)))
      ("saved" (logior mflags nnus-summary--mflag-saved))
      ("unsaved"
       (logand mflags (lognot nnus-summary--mflag-saved)))
      ("seen" (logand mflags (lognot nnus-summary--mflag-unseen)))
      ("unseen" (logior mflags nnus-summary--mflag-unseen))
      ("downloadable"
       (logior mflags nnus-summary--mflag-downloadable))
      ("undownloadable"
       (logand mflags (lognot nnus-summary--mflag-downloadable)))
      (_ mflags))))

(defun nnus-summary--apply-local-mflags (aids fn)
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
    (dolist (slice nnus-summary--window-cache)
      (let ((srows (plist-get slice :rows)))
        (dotimes (i (length srows))
          (let* ((r (aref srows i))
                 (a (nnus-summary--row-aid r)))
            (when (or (eq aids 'all) (gethash a aid-table))
              (aset r 3 (funcall fn (aref r 3))))))))
    ;; Update currently rendered rows and collect dirty indices.
    (dotimes (i (length nnus-summary--rows))
      (let* ((r (aref nnus-summary--rows i))
             (a (nnus-summary--row-aid r)))
        (when (or (eq aids 'all) (gethash a aid-table))
          (aset r 3 (funcall fn (aref r 3)))
          (push i dirty-rels))))
    (cond
     ((null dirty-rels) nil)
     ((<= (length dirty-rels) 8)
      (let ((ok t))
        (dolist (rel dirty-rels)
          (unless (nnus-summary--repaint-row-in-place rel)
            (setq ok nil)))
        (unless ok
          (unless (nnus-summary--refresh-viewport-in-place)
            (nnus-summary--refresh-buffer (current-buffer))))))
     (t
      (unless (nnus-summary--refresh-viewport-in-place)
        (nnus-summary--refresh-buffer (current-buffer)))
      (nnus-summary--goto-index-in-buffer
       nnus-summary--anchor-index)))))

(defun nnus-summary--refresh-visible-from-daemon ()
  "Clear local window cache and redraw current viewport from `nnusd'."
  (setq nnus-summary--window-cache nil)
  (when (> nnus-summary--total 0)
    (let* ((page-h (nnus-summary--page-height))
           (screen-row (max 0 (- nnus-summary--anchor-index
                                 nnus-summary--start-index)))
           (slice
            (if nnus-summary--anchor-aid
                (nnus-summary--fetch-and-cache
                 :anchor nnus-summary--anchor-aid
                 :prev-index nnus-summary--anchor-index
                 :before page-h
                 :after (* 2 page-h))
              (nnus-summary--fetch-and-cache
               :at "first"
               :before 0
               :after (* 2 page-h))))
           (idx (plist-get slice :index)))
      (nnus-summary--apply-slice-viewport
       slice (max 0 (- idx screen-row)) page-h idx))))

(define-widget 'nnus-summary-footer 'default
  "Zero-pixel-measure single-line footer block widget for Summary."
  :textui-layout #'nnus-summary--footer-layout
  :textui-attach #'nnus-summary--footer-attach)

(defun nnus-summary--render (_state)
  "Render `*nnus-summary*' as a TextUI block-only frame list."
  (let* ((title (format "%s  [%s  %d/%d unread]"
                        nnus-summary--group-name
                        nnus-summary--server-name
                        nnus-summary--unread
                        nnus-summary--total))
         (eph (nnus-summary--header-badges))
         (pend (if (> nnus-summary--pending-new 0)
                   (format "  +%d new (M-g)" nnus-summary--pending-new)
                 ""))
         (stat (if (and nnus-summary--status
                        (not (string-empty-p nnus-summary--status)))
                   (format "  %s" nnus-summary--status)
                 ""))
         (footer (nnus-summary--footer-string)))
    (list
     (list :type 'nnus-summary-header
           :title title
           :ephemeral eph
           :pending pend
           :status stat)
     (list :type 'nnus-summary-rows
           :rows nnus-summary--rows
           :guides nnus-summary--guides
           :start-index nnus-summary--start-index
           :syncing (and nnus-summary--sync-job t))
     (list :type 'nnus-summary-footer
           :text footer))))

;;;; Row inspection and point placement

(defun nnus-summary--aid-at-point ()
  "Return the `aid' on the current Summary line, or nil."
  (get-text-property (line-beginning-position) 'nnus-aid))

(defun nnus-summary--index-at-point ()
  "Return the zero-based global snapshot index at point, or nil."
  (get-text-property (line-beginning-position) 'nnus-index))

(defun nnus-summary--first-row-pos ()
  "Return buffer position of the first rendered Summary row, or nil."
  (save-excursion
    (goto-char (point-min))
    (let ((pos (if (get-text-property (point) 'nnus-aid)
                   (point)
                 (next-single-property-change (point) 'nnus-aid))))
      (and pos (get-text-property pos 'nnus-aid) pos))))

(defun nnus-summary--goto-index-in-buffer (target-index)
  "Move point in the rendered Summary buffer to global TARGET-INDEX.
Returns non-nil if TARGET-INDEX is currently rendered."
  (let* ((n (length nnus-summary--rows))
         (start nnus-summary--start-index))
    (when (and (> n 0)
               (>= target-index start)
               (< target-index (+ start n)))
      (let ((first (nnus-summary--first-row-pos))
            (rel (- target-index start)))
        (when first
          (goto-char first)
          (forward-line rel)
          (beginning-of-line)
          (let ((aid (nnus-summary--aid-at-point)))
            (when aid
              (setq nnus-summary--anchor-aid aid
                    nnus-summary--anchor-index target-index))
            (when-let* ((win (get-buffer-window (current-buffer) t)))
              (set-window-point win (point))
              (set-window-start win (point-min) t))
            t))))))

(defun nnus-summary--goto-aid-in-buffer (aid)
  "Move point in the rendered Summary buffer to AID, returning non-nil."
  (let ((n (length nnus-summary--rows))
        (found nil)
        (i 0))
    (while (and (< i n) (not found))
      (when (eql (nnus-summary--row-aid (aref nnus-summary--rows i))
                 aid)
        (setq found (+ nnus-summary--start-index i)))
      (setq i (1+ i)))
    (and found (nnus-summary--goto-index-in-buffer found))))

(defun nnus-summary--capture-anchor ()
  "Capture current Summary row anchor for coalesced refreshes."
  (or (nnus-summary--aid-at-point) nnus-summary--anchor-aid))

(defun nnus-summary--restore-anchor (anchor)
  "Restore Summary point to ANCHOR `aid' after `textui-refresh'."
  (buffer-disable-undo)
  (or (and anchor (nnus-summary--goto-aid-in-buffer anchor))
      (nnus-summary--goto-index-in-buffer
       nnus-summary--anchor-index)))

;;;; 3-window local prefetch cache and `snap_expired' retry

(defun nnus-summary--cache-put (slice)
  "Insert SLICE plist into the 3-entry MRU local window cache."
  (let ((snap (plist-get slice :snap)))
    (setq nnus-summary--window-cache
          (cons slice
                (seq-take
                 (seq-filter
                  (lambda (c) (eql (plist-get c :snap) snap))
                  nnus-summary--window-cache)
                 (1- nnus-summary--cache-limit))))))

(defun nnus-summary--cache-find (snap start end)
  "Return a cached slice for SNAP covering `[START, END)', or nil."
  (seq-find
   (lambda (c)
     (and (eql (plist-get c :snap) snap)
          (<= (plist-get c :start) start)
          (>= (plist-get c :end) end)))
   nnus-summary--window-cache))

(defun nnus-summary--apply-slice-viewport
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
    (setq nnus-summary--total total
          nnus-summary--start-index clamped-start
          nnus-summary--rows vis-rows
          nnus-summary--guides vis-guides
          nnus-summary--origins vis-origins
          nnus-summary--last-page-h page-h
          nnus-summary--anchor-index clamped-target
          nnus-summary--anchor-aid
          (when (> vis-n 0)
            (nnus-summary--row-aid
             (aref vis-rows (- clamped-target clamped-start)))))
    (unless (nnus-summary--refresh-viewport-in-place)
      (nnus-summary--refresh-buffer (current-buffer)))
    (nnus-summary--goto-index-in-buffer clamped-target)))

(defun nnus-summary--rpc-with-snap-retry (method params)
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
                        nnus-summary--snap-next)))
               (unless (integerp next-snap)
                 (signal (car err) (cdr err)))
               (setq nnus-summary--snap next-snap
                     nnus-summary--snap-next nil
                     nnus-summary--pending-new 0
                     nnus-summary--window-cache nil)
               (plist-put req :snap next-snap)
               (car (nnus-ipc-call method req)))
           (signal (car err) (cdr err))))))))

(cl-defun nnus-summary--fetch-and-cache
    (&key anchor artnum at prev-index before after)
  "Fetch a window slice from `nnusd', cache it, and return slice plist.
ANCHOR, ARTNUM, AT, PREV-INDEX, BEFORE, and AFTER map directly to
the corresponding `view.window' RPC parameters."
  (let* ((page-h (nnus-summary--page-height))
         (bef (or before page-h))
         (aft (or after (* 2 page-h)))
         (params (list :view nnus-summary--view
                       :snap nnus-summary--snap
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
    (let* ((res (nnus-summary--rpc-with-snap-retry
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
                               :key #'nnus-summary--row-aid)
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
      (setq nnus-summary--snap snap
            nnus-summary--total total)
      (nnus-summary--cache-put slice)
      slice)))

(defun nnus-summary--show-index (target-index &optional screen-row)
  "Display global TARGET-INDEX, placing it near SCREEN-ROW when given."
  (let* ((total nnus-summary--total)
         (page-h (nnus-summary--page-height)))
    (if (<= total 0)
        (progn
          (setq nnus-summary--rows []
                nnus-summary--guides []
                nnus-summary--origins nil
                nnus-summary--start-index 0
                nnus-summary--anchor-index 0
                nnus-summary--anchor-aid nil)
          (nnus-summary--refresh-buffer (current-buffer)))
      (let* ((clamped (max 0 (min (1- total) target-index)))
             (max-start (max 0 (- total page-h)))
             (desired-start
              (if screen-row
                  (max 0 (min max-start (- clamped screen-row)))
                (cond
                 ((< clamped nnus-summary--start-index) clamped)
                 ((>= clamped (+ nnus-summary--start-index page-h))
                  (max 0 (- clamped (1- page-h))))
                 (t nnus-summary--start-index))))
             (desired-end (min total (+ desired-start page-h)))
             (cached (nnus-summary--cache-find
                      nnus-summary--snap desired-start desired-end)))
        (if cached
            (nnus-summary--apply-slice-viewport
             cached desired-start page-h clamped)
          (let* ((n (length nnus-summary--rows))
                 (edge-aid
                  (cond
                   ((= n 0) nnus-summary--anchor-aid)
                   ((>= clamped (+ nnus-summary--start-index n))
                    (nnus-summary--row-aid
                     (aref nnus-summary--rows (1- n))))
                   ((< clamped nnus-summary--start-index)
                    (nnus-summary--row-aid
                     (aref nnus-summary--rows 0)))
                   (t nnus-summary--anchor-aid)))
                 (edge-idx
                  (cond
                   ((= n 0) nnus-summary--anchor-index)
                   ((>= clamped (+ nnus-summary--start-index n))
                    (+ nnus-summary--start-index (1- n)))
                   ((< clamped nnus-summary--start-index)
                    nnus-summary--start-index)
                   (t nnus-summary--anchor-index)))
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
                    (nnus-summary--fetch-and-cache
                     :at "first" :before 0 :after (* 2 page-h)))
                   ((= clamped (1- total))
                    (nnus-summary--fetch-and-cache
                     :at "last" :before (* 2 page-h) :after 0))
                   (t
                    (nnus-summary--fetch-and-cache
                     :anchor edge-aid
                     :prev-index clamped
                     :before before
                     :after after)))))
            (nnus-summary--apply-slice-viewport
             slice desired-start page-h clamped)))))))

(defun nnus-summary--adopt-snap
    (next-snap &optional keep-screen-row anchor-override in-place)
  "Switch active snapshot to NEXT-SNAP, preserving current anchor.
When KEEP-SCREEN-ROW is non-nil, keep the anchor on its current
screen row.  When ANCHOR-OVERRIDE is non-nil, anchor at that `aid'.
When IN-PLACE is non-nil, keep existing block widgets so the
viewport updates in place without a full `textui-refresh'."
  (let* ((anchor (or anchor-override nnus-summary--anchor-aid))
         (prev-idx nnus-summary--anchor-index)
         (screen-row
          (and keep-screen-row
               (max 0 (- nnus-summary--anchor-index
                         nnus-summary--start-index))))
         (page-h (nnus-summary--page-height)))
    (setq nnus-summary--snap next-snap
          nnus-summary--snap-next nil
          nnus-summary--pending-new 0
          nnus-summary--window-cache nil)
    (unless in-place
      (setq nnus-summary--rows-widget nil
            nnus-summary--footer-widget nil))
    (let* ((slice
            (if anchor
                (nnus-summary--fetch-and-cache
                 :anchor anchor
                 :prev-index prev-idx
                 :before page-h
                 :after (* 2 page-h))
              (nnus-summary--fetch-and-cache
               :at "first-unread"
               :before page-h
               :after (* 2 page-h))))
           (idx (plist-get slice :index))
           (start (if screen-row
                      (max 0 (- idx screen-row))
                    (max 0 (- idx (/ page-h 4))))))
      (nnus-summary--apply-slice-viewport slice start page-h idx)
      (when in-place
        (unless (nnus-summary--repaint-header-in-place)
          (nnus-summary--refresh-buffer (current-buffer)))))))

;;;; Resize debounce and daemon event handling

(defun nnus-summary--on-resize (&optional _frame)
  "Debounced handler for Summary window height changes."
  (when (timerp nnus-summary--resize-timer)
    (cancel-timer nnus-summary--resize-timer))
  (let ((buf (current-buffer)))
    (setq nnus-summary--resize-timer
          (run-at-time
           0.05 nil
           (lambda ()
             (when (buffer-live-p buf)
               (with-current-buffer buf
                 (setq nnus-summary--resize-timer nil)
                 (when (and nnus-summary--view
                            (> nnus-summary--total 0))
                   (let* ((win (get-buffer-window buf t))
                          (w (and (window-live-p win)
                                  (max 0 (1- (window-body-width win)))))
                          (page-h (nnus-summary--page-height)))
                     (when (or (not (eql page-h
                                         nnus-summary--last-page-h))
                               (not (and (boundp 'textui--last-width)
                                         (eql w textui--last-width))))
                       (let ((row (max 0 (- nnus-summary--anchor-index
                                            nnus-summary--start-index))))
                         (nnus-summary--show-index
                          nnus-summary--anchor-index row))))))))))))

(defun nnus-summary--schedule-adopt-snap (buf view-id snap)
  "Schedule `nnus-summary--adopt-snap' off the IPC filter stack.
Only adopts SNAP if BUF is live and still bound to VIEW-ID."
  (when view-id
    (run-at-time
     0 nil
     (lambda ()
       (when (buffer-live-p buf)
         (with-current-buffer buf
           (when (and view-id
                      (eql nnus-summary--view view-id)
                      (= nnus-summary--total 0))
             (nnus-summary--adopt-snap snap nil))))))))

(defun nnus-summary--handle-event (topic payload)
  "Handle unsolicited `nnusd' TOPIC PAYLOAD for `*nnus-summary*'."
  (when-let* ((buf (get-buffer nnus-summary-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (pcase topic
          ("view.grew"
           (when (eql (plist-get payload :view) nnus-summary--view)
             (let ((next-snap (plist-get payload :snap_next))
                   (pending (or (plist-get payload :pending) 0)))
               (setq nnus-summary--snap-next next-snap
                     nnus-summary--pending-new
                     (+ nnus-summary--pending-new pending))
               (if (and (= nnus-summary--total 0)
                        (= nnus-summary--limit-depth 0))
                   (progn
                     (setq nnus-summary--status nil)
                     (nnus-summary--schedule-adopt-snap
                      buf nnus-summary--view next-snap))
                 (nnus-window-request-refresh buf)))))
          ("job.state"
           (when (and nnus-summary--sync-job
                      (eql (plist-get payload :job)
                           nnus-summary--sync-job))
             (let ((st (plist-get payload :state)))
               (cond
                ((equal st "done")
                 (setq nnus-summary--sync-job nil
                       nnus-summary--status nil)
                 (if (and (= nnus-summary--total 0)
                          (= nnus-summary--limit-depth 0)
                          nnus-summary--snap-next)
                     (nnus-summary--schedule-adopt-snap
                      buf nnus-summary--view nnus-summary--snap-next)
                   (when-let* ((vid nnus-summary--view))
                     (run-at-time
                      0 nil
                      (lambda ()
                        (when (buffer-live-p buf)
                          (with-current-buffer buf
                            (when (and vid
                                       (eql nnus-summary--view vid))
                              (nnus-summary--refresh-visible-from-daemon)
                              (nnus-summary--repaint-header-in-place)))))))))
                ((equal st "failed")
                 (let ((err (or (plist-get payload :error)
                                "sync failed")))
                   (setq nnus-summary--sync-job nil
                         nnus-summary--status
                         (format "sync error: %s" err))
                   (nnus-window-request-refresh buf)
                   (message "nnus: %s: %s"
                            nnus-summary--group-name err)))))))
          ("group.counts"
           (when-let* ((rows (plist-get payload :rows)))
             (seq-doseq (r rows)
               (when (eql (aref r 0) nnus-summary--gid)
                 (setq nnus-summary--unread (aref r 1))
                 (nnus-window-request-refresh buf)))))
          ("article.referred"
           (when (eql (plist-get payload :view) nnus-summary--view)
             (let ((job (plist-get payload :job))
                   (pending nnus-summary--refer-pending)
                   (vid nnus-summary--view))
               (if (and pending
                        (eql (plist-get pending :job) job))
                   (let ((mode (plist-get pending :mode))
                         (sel-p (plist-get pending :select-p)))
                     (plist-put pending :event payload)
                     (run-at-time
                      0 nil
                      (lambda ()
                        (when (buffer-live-p buf)
                          (with-current-buffer buf
                            (when (and (eql nnus-summary--view vid)
                                       nnus-summary--refer-pending
                                       (eql (plist-get
                                             nnus-summary--refer-pending
                                             :job)
                                            job))
                              (setq nnus-summary--refer-pending nil)
                              (nnus-summary--apply-refer-outcome
                               mode payload sel-p)))))))
                 (when-let* ((snap (plist-get payload :snap)))
                   (when (and vid
                              (integerp snap)
                              (not (eql snap nnus-summary--snap)))
                     (run-at-time
                      0 nil
                      (lambda ()
                        (when (buffer-live-p buf)
                          (with-current-buffer buf
                            (when (and vid
                                       (eql nnus-summary--view vid))
                              (nnus-summary--adopt-snap
                               snap t)))))))))))))))))

(defun nnus-summary--close-daemon-view (merge-seen)
  "Close the daemon view handle for the current buffer if still open.
When MERGE-SEEN is non-nil and view is not ephemeral, merge displayed
article numbers into `mark[seen]'."
  (when (and nnus-summary--view (not nnus-summary--closed))
    (let ((vh nnus-summary--view)
          (do-merge (and merge-seen (not nnus-summary--ephemeral))))
      (setq nnus-summary--closed t
            nnus-summary--view nil)
      (when (nnus-ipc-connected-p)
        (ignore-errors
          (nnus-ipc-call
           "view.close"
           (list :view vh
                 :merge_seen (if do-merge t :false))))))))

(defun nnus-summary--on-kill ()
  "Release timers, hooks, and daemon view handle when buffer dies."
  (setq nnus-summary--open-seq (1+ nnus-summary--open-seq)
        nnus-summary--search-seq (1+ nnus-summary--search-seq)
        nnus-summary--view-op-seq (1+ nnus-summary--view-op-seq))
  (when (timerp nnus-summary--resize-timer)
    (cancel-timer nnus-summary--resize-timer))
  (setq nnus-summary--resize-timer nil)
  (remove-hook 'nnus-ipc-event-functions #'nnus-summary--handle-event)
  (nnus-summary--close-daemon-view nil))

;;;; Public entry point for opening `*nnus-summary*'

(defun nnus-summary--apply-open-result
    (buf res mode sort all last return-to include-ticked
         include-dormant select-first anchor-aid screen-row on-ready)
  "Populate Summary buffer BUF from `view.open' response RES.
Applies view metadata (MODE, SORT, ALL, LAST, RETURN-TO,
INCLUDE-TICKED, INCLUDE-DORMANT), loads the initial slice anchored at
ANCHOR-AID / SCREEN-ROW or first-unread, optionally runs SELECT-FIRST,
and invokes ON-READY."
  (let ((vh (plist-get res :view))
        (snap (plist-get res :snap))
        (gid (plist-get res :gid))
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
        (sunidx (or (plist-get res :unindexed) 0)))
    (with-current-buffer buf
      (setq nnus-summary--view vh
            nnus-summary--snap snap
            nnus-summary--snap-next nil
            nnus-summary--pending-new 0
            nnus-summary--gid gid
            nnus-summary--group-name gname
            nnus-summary--server-name sname
            nnus-summary--mode (or mode 'threaded)
            nnus-summary--sort (or sort 'activity)
            nnus-summary--all (and all t)
            nnus-summary--last last
            nnus-summary--ephemeral eph
            nnus-summary--return-to (or return-to 'group)
            nnus-summary--search-query sq
            nnus-summary--search-scope sc
            nnus-summary--search-partial spart
            nnus-summary--search-unindexed sunidx
            nnus-summary--origins nil
            nnus-summary--total total
            nnus-summary--unread unread
            nnus-summary--unseen unseen
            nnus-summary--sync-job job
            nnus-summary--refer-pending nil
            nnus-summary--status
            (when job (format "syncing #%d..." job))
            nnus-summary--rows []
            nnus-summary--guides []
            nnus-summary--start-index 0
            nnus-summary--anchor-aid nil
            nnus-summary--anchor-index 0
            nnus-summary--window-cache nil
            nnus-summary--header-widget nil
            nnus-summary--rows-widget nil
            nnus-summary--footer-widget nil
            nnus-summary--last-page-h nil
            nnus-summary--include-ticked (and include-ticked t)
            nnus-summary--include-dormant (and include-dormant t)
            nnus-summary--process-count 0
            nnus-summary--limit-depth 0
            nnus-summary--limit-label ""
            nnus-summary--sort-label ""
            nnus-summary--current-article nil
            nnus-summary--article-history nil
            nnus-summary--last-search-regexp nil
            nnus-summary--expanded-config nil
            nnus-summary--closed nil)
      (if (> total 0)
          (let* ((page-h (nnus-summary--page-height))
                 (slice
                  (if anchor-aid
                      (nnus-summary--fetch-and-cache
                       :anchor anchor-aid
                       :before page-h
                       :after (* 2 page-h))
                    (nnus-summary--fetch-and-cache
                     :at "first-unread"
                     :before page-h
                     :after (* 2 page-h))))
                 (idx (plist-get slice :index))
                 (row-off (or screen-row (/ page-h 4)))
                 (start (max 0 (- idx row-off))))
            (nnus-summary--apply-slice-viewport
             slice start page-h idx)
            (when (and select-first nnus-summary--anchor-aid)
              (nnus-summary-select-article)))
        (nnus-summary--refresh-buffer buf)
        (when (and job (nnus-ipc-should-wait-p t t))
          (let ((w (nnus-ipc-wait-jobs
                    job nil (format "Syncing %s" gname))))
            (when (and (eq (plist-get w :status) 'done)
                       nnus-summary--snap-next)
              (nnus-summary--adopt-snap
               nnus-summary--snap-next nil)
              (when (and select-first nnus-summary--anchor-aid)
                (nnus-summary-select-article))))))
      (when (functionp on-ready)
        (funcall on-ready buf)))))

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
  (when-let* ((old (get-buffer nnus-summary-buffer-name)))
    (when (buffer-live-p old)
      (with-current-buffer old
        (setq nnus-summary--search-seq
              (1+ nnus-summary--search-seq))
        (nnus-summary--close-daemon-view nil))))
  (let ((params (list :mode (symbol-name (or mode 'threaded))
                      :sort (symbol-name (or sort 'activity))
                      :all (if all t :false)
                      :ephemeral (if ephemeral t :false)
                      :include_ticked (if include-ticked t :false)
                      :include_dormant (if include-dormant t :false)
                      :auto_sync (if auto-sync t :false)))
        (do-sync (or sync
                     (and (fboundp 'nnus-ipc-should-wait-p)
                          (nnus-ipc-should-wait-p t t)))))
    (when group
      (setq params (plist-put params :group group)))
    (when server
      (setq params (plist-put params :server server)))
    (when server-id
      (setq params (plist-put params :server_id server-id)))
    (when group-name
      (setq params (plist-put params :group_name group-name)))
    (when last
      (setq params (plist-put params :last last)))
    (if do-sync
        (let* ((res (car (nnus-ipc-call "view.open" params)))
               (buf (nnus-window-open-role
                     'summary nnus-summary-buffer-name
                     #'nnus-summary-mode #'nnus-summary--render nil)))
          (with-current-buffer buf
            (setq nnus-summary--open-seq
                  (1+ nnus-summary--open-seq)))
          (nnus-summary--apply-open-result
           buf res mode sort all last return-to
           include-ticked include-dormant
           select-first anchor-aid screen-row on-ready)
          buf)
      (let* ((buf (nnus-window-open-role
                   'summary nnus-summary-buffer-name
                   #'nnus-summary-mode #'nnus-summary--render nil))
             (seq nil))
        (with-current-buffer buf
          (setq nnus-summary--open-seq (1+ nnus-summary--open-seq)
                seq nnus-summary--open-seq
                nnus-summary--view nil
                nnus-summary--snap 0
                nnus-summary--snap-next nil
                nnus-summary--pending-new 0
                nnus-summary--gid (if (integerp group) group nil)
                nnus-summary--group-name
                (or group-name
                    (and (not (string-empty-p nnus-summary--group-name))
                         nnus-summary--group-name)
                    "")
                nnus-summary--return-to (or return-to 'group)
                nnus-summary--total 0
                nnus-summary--unread 0
                nnus-summary--unseen 0
                nnus-summary--rows []
                nnus-summary--guides []
                nnus-summary--window-cache nil
                nnus-summary--header-widget nil
                nnus-summary--rows-widget nil
                nnus-summary--footer-widget nil
                nnus-summary--status "opening..."
                nnus-summary--closed nil)
          (nnus-summary--refresh-buffer buf))
        (nnus-ipc-call-async
         "view.open" params
         (lambda (res _blob)
           (if (and (buffer-live-p buf)
                    (eql seq (buffer-local-value
                              'nnus-summary--open-seq buf)))
               (nnus-summary--apply-open-result
                buf res mode sort all last return-to
                include-ticked include-dormant
                select-first anchor-aid screen-row on-ready)
             (when-let* ((vh (plist-get res :view)))
               (when (and (integerp vh) (nnus-ipc-connected-p))
                 (nnus-ipc-call-async
                  "view.close"
                  (list :view vh :merge_seen :false)
                  #'ignore #'ignore)))))
         (lambda (err)
           (when (and (buffer-live-p buf)
                      (eql seq (buffer-local-value
                                'nnus-summary--open-seq buf)))
             (let ((msg (or (plist-get err :msg)
                            (plist-get err :code)
                            "open failed")))
               (with-current-buffer buf
                 (setq nnus-summary--status
                       (format "open failed: %s" msg))
                 (nnus-summary--refresh-buffer buf))
               (message "nnus: %s" msg)))))
        buf))))

;;;###autoload
(cl-defun nnus-summary-open-search
    (query &key (scope "all")
           (mode nnus-summary-default-mode)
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
    (when-let* ((old (get-buffer nnus-summary-buffer-name)))
      (when (buffer-live-p old)
        (with-current-buffer old
          (setq nnus-summary--search-seq
                (1+ nnus-summary--search-seq)
                nnus-summary--view-op-seq
                (1+ nnus-summary--view-op-seq))
          (nnus-summary--close-daemon-view nil))))
    (let ((params (list :q trimmed
                        :scope (or scope "all")
                        :mode (symbol-name (or mode 'threaded))
                        :sort (symbol-name (or sort 'activity))
                        :limit (max 1 (or limit 10000))))
          (do-sync (or sync
                       (and (fboundp 'nnus-ipc-should-wait-p)
                            (nnus-ipc-should-wait-p t t)))))
      (when (and (stringp title) (not (string-empty-p title)))
        (setq params (plist-put params :title title)))
      (cl-flet ((apply-search (buf res)
                  (let ((total (or (plist-get res :total) 0))
                        (part (eq (plist-get res :partial) t))
                        (unidx (or (plist-get res :unindexed) 0)))
                    (nnus-summary--apply-open-result
                     buf res mode sort t nil return-to nil nil
                     select-first nil nil nil)
                    (cond
                     ((and (= total 0) part (> unidx 0))
                      (message
                       "No search matches (partial: %d unindexed)"
                       unidx))
                     ((= total 0)
                      (message "No articles matched search query"))
                     ((and part (> unidx 0))
                      (message
                       "Search matched %d article%s (partial: %d unindexed)"
                       total (if (= total 1) "" "s") unidx))))))
        (if do-sync
            (let* ((res (car (nnus-ipc-call "search.query" params)))
                   (buf (nnus-window-open-role
                         'summary nnus-summary-buffer-name
                         #'nnus-summary-mode #'nnus-summary--render nil)))
              (with-current-buffer buf
                (setq nnus-summary--open-seq
                      (1+ nnus-summary--open-seq)))
              (apply-search buf res)
              buf)
          (let* ((buf (nnus-window-open-role
                       'summary nnus-summary-buffer-name
                       #'nnus-summary-mode #'nnus-summary--render nil))
                 (seq nil))
            (with-current-buffer buf
              (setq nnus-summary--open-seq (1+ nnus-summary--open-seq)
                    seq nnus-summary--open-seq
                    nnus-summary--view nil
                    nnus-summary--snap 0
                    nnus-summary--snap-next nil
                    nnus-summary--pending-new 0
                    nnus-summary--gid nil
                    nnus-summary--group-name
                    (or title (format "search: %s" trimmed))
                    nnus-summary--return-to (or return-to 'group)
                    nnus-summary--total 0
                    nnus-summary--unread 0
                    nnus-summary--unseen 0
                    nnus-summary--rows []
                    nnus-summary--guides []
                    nnus-summary--window-cache nil
                    nnus-summary--header-widget nil
                    nnus-summary--rows-widget nil
                    nnus-summary--footer-widget nil
                    nnus-summary--status "searching..."
                    nnus-summary--closed nil)
              (nnus-summary--refresh-buffer buf))
            (nnus-ipc-call-async
             "search.query" params
             (lambda (res _blob)
               (if (and (buffer-live-p buf)
                        (eql seq (buffer-local-value
                                  'nnus-summary--open-seq buf)))
                   (apply-search buf res)
                 (when-let* ((vh (plist-get res :view)))
                   (when (and (integerp vh) (nnus-ipc-connected-p))
                     (nnus-ipc-call-async
                      "view.close"
                      (list :view vh :merge_seen :false)
                      #'ignore #'ignore)))))
             (lambda (err)
               (when (and (buffer-live-p buf)
                          (eql seq (buffer-local-value
                                    'nnus-summary--open-seq buf)))
                 (let ((msg (or (plist-get err :msg)
                                (plist-get err :code)
                                "search failed")))
                   (with-current-buffer buf
                     (setq nnus-summary--status
                           (format "search failed: %s" msg))
                     (nnus-summary--refresh-buffer buf))
                   (message "nnus: %s" msg)))))
            buf))))))

;;;; Interactive virtual scrolling commands

(defun nnus-summary-next-line (&optional n)
  "Move down N articles in `*nnus-summary*', fetching slices as needed."
  (interactive "p")
  (when (> nnus-summary--total 0)
    (let* ((cur (or (nnus-summary--index-at-point)
                    nnus-summary--anchor-index))
           (target (max 0 (min (1- nnus-summary--total)
                               (+ cur (or n 1))))))
      (unless (nnus-summary--goto-index-in-buffer target)
        (nnus-summary--show-index target)))))

(defun nnus-summary-previous-line (&optional n)
  "Move up N articles in `*nnus-summary*', fetching slices as needed."
  (interactive "p")
  (nnus-summary-next-line (- (or n 1))))

(defun nnus-summary-page-down (&optional arg)
  "Scroll forward one screen in `*nnus-summary*' (or ARG lines)."
  (interactive "P")
  (when (> nnus-summary--total 0)
    (let* ((page-h (nnus-summary--page-height))
           (step (if arg
                     (prefix-numeric-value arg)
                   (max 1 (- page-h next-screen-context-lines))))
           (target (min (1- nnus-summary--total)
                        (+ nnus-summary--anchor-index step)))
           (new-start (min (max 0 (- nnus-summary--total page-h))
                           (+ nnus-summary--start-index step))))
      (nnus-summary--show-index target (max 0 (- target new-start))))))

(defun nnus-summary-page-up (&optional arg)
  "Scroll backward one screen in `*nnus-summary*' (or ARG lines)."
  (interactive "P")
  (when (> nnus-summary--total 0)
    (let* ((page-h (nnus-summary--page-height))
           (step (if arg
                     (prefix-numeric-value arg)
                   (max 1 (- page-h next-screen-context-lines))))
           (target (max 0 (- nnus-summary--anchor-index step)))
           (new-start (max 0 (- nnus-summary--start-index step))))
      (nnus-summary--show-index target (max 0 (- target new-start))))))

(defun nnus-summary-wheel-down ()
  "Scroll down three articles in `*nnus-summary*' on mouse wheel."
  (interactive)
  (nnus-summary-page-down 3))

(defun nnus-summary-wheel-up ()
  "Scroll up three articles in `*nnus-summary*' on mouse wheel."
  (interactive)
  (nnus-summary-page-up 3))

(defun nnus-summary-beginning-of-buffer ()
  "Jump to the first article in the Summary snapshot."
  (interactive)
  (when (> nnus-summary--total 0)
    (nnus-summary--show-index 0 0)))

(defun nnus-summary-end-of-buffer ()
  "Jump to the last article in the Summary snapshot."
  (interactive)
  (when (> nnus-summary--total 0)
    (let ((page-h (nnus-summary--page-height)))
      (nnus-summary--show-index
       (1- nnus-summary--total) (1- page-h)))))

;;;; Point-only unread and subject navigation (`M-n', `M-p', `G g')

(defun nnus-summary--step-nav (dir pred count &optional quiet)
  "Jump point via `view.next' in DIR matching PRED by COUNT.
Returns the target `aid' when found, or nil if none exists.  When
QUIET is non-nil, suppress the no-more-articles message."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((n (max 1 (abs (or count 1))))
         (eff-dir (if (< (or count 1) 0) (- dir) dir))
         (params (list :view nnus-summary--view
                       :snap nnus-summary--snap
                       :dir eff-dir
                       :pred pred
                       :n n)))
    (when nnus-summary--anchor-aid
      (setq params (plist-put params :from nnus-summary--anchor-aid)))
    (let* ((res (nnus-summary--rpc-with-snap-retry "view.next" params))
           (aid (plist-get res :aid))
           (idx (plist-get res :index)))
      (if (and aid idx)
          (progn
            (unless (nnus-summary--goto-index-in-buffer idx)
              (nnus-summary--show-index
               idx (/ (nnus-summary--page-height) 3)))
            aid)
        (unless quiet
          (message "No more %s articles" pred))
        nil))))

(defun nnus-summary-next-unread-subject (&optional n)
  "Move point to the Nth next unread subject without selecting it."
  (interactive "p")
  (nnus-summary--step-nav 1 "unread" (or n 1)))

(defun nnus-summary-prev-unread-subject (&optional n)
  "Move point to the Nth previous unread subject without selecting it."
  (interactive "p")
  (nnus-summary--step-nav -1 "unread" (or n 1)))

(defun nnus-summary-goto-subject (article)
  "Move point to ARTICLE (article number or `aid') in `*nnus-summary*'."
  (interactive "nArticle number (or negative for aid): ")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((page-h (nnus-summary--page-height))
         (slice
          (if (< article 0)
              (nnus-summary--fetch-and-cache
               :anchor (- article)
               :before page-h
               :after (* 2 page-h))
            (condition-case nil
                (nnus-summary--fetch-and-cache
                 :artnum article
                 :before page-h
                 :after (* 2 page-h))
              (nnus-ipc-rpc-error
               (nnus-summary--fetch-and-cache
                :anchor article
                :before page-h
                :after (* 2 page-h))))))
         (idx (plist-get slice :index)))
    (when (plist-get slice :fallback)
      (user-error "Article %d is not in the current view" article))
    (nnus-summary--apply-slice-viewport
     slice (max 0 (- idx (/ page-h 3))) page-h idx)))

;;;; Display, rescan, reselect, help, and exit commands

(defun nnus-summary-recenter ()
  "Center the current article row inside the Summary window."
  (interactive)
  (when (> nnus-summary--total 0)
    (let ((mid (/ (nnus-summary--page-height) 2)))
      (nnus-summary--show-index nnus-summary--anchor-index mid))))

(defun nnus-summary-expand-window (&optional arg)
  "Toggle `*nnus-summary*' taking up the full Emacs frame.
With prefix argument ARG, restore the split role layout."
  (interactive "P")
  (if (or arg (window-configuration-p nnus-summary--expanded-config))
      (when (window-configuration-p nnus-summary--expanded-config)
        (let ((cfg nnus-summary--expanded-config))
          (setq nnus-summary--expanded-config nil)
          (set-window-configuration cfg)))
    (setq nnus-summary--expanded-config (current-window-configuration))
    (delete-other-windows))
  (nnus-summary--on-resize))

(defun nnus-summary-symbolic-argument (char)
  "Read symbolic prefix CHAR and execute the following Summary command."
  (interactive "cSymbolic argument: ")
  (let* ((nnus-summary--symbolic-arg char)
         (keys (read-key-sequence-vector
                (format "Symbolic (%c)- " char)))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (call-interactively cmd)))

(defun nnus-summary-describe-group (&optional refresh)
  "Describe the current newsgroup in the echo area.
With prefix argument REFRESH, re-fetch descriptions from the server."
  (interactive "P")
  (unless nnus-summary--gid
    (user-error "No active group in summary"))
  (let* ((gid nnus-summary--gid)
         (name nnus-summary--group-name)
         (res (car (nnus-ipc-call
                    "group.describe"
                    (list :groups (vector gid)
                          :refresh (if refresh t :false)))))
         (rows (plist-get res :rows))
         (jobs (plist-get res :jobs))
         (skipped (plist-get res :refresh_skipped))
         (desc (and (vectorp rows)
                    (> (length rows) 0)
                    (aref (aref rows 0) 1)))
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
                 (frows (plist-get fresh :rows)))
            (when (and (vectorp frows) (> (length frows) 0))
              (setq desc (aref (aref frows 0) 1)
                    has-jobs nil))))))
    (cond
     (has-jobs
      (message "%s: %s (refreshing in background...)"
               name (or desc "(fetching...)")))
     ((equal skipped "cold_auth")
      (message "%s: %s (cached; C-u to refresh)"
               name (or desc "(no description)")))
     ((and (stringp desc) (not (string-empty-p desc)))
      (message "%s: %s" name desc))
     (t
      (message "%s: no description available" name)))))

(defun nnus-summary-describe-briefly ()
  "Display a brief summary of `*nnus-summary*' keybindings."
  (interactive)
  (message "%s"
           (concat
            "C-n/C-p scroll, M-n/M-p unread, G g goto, "
            "M-g rescan, C-x C-s reselect, = expand, "
            "q exit, Q quit-no-update, Z N/P next/prev group")))

(defun nnus-summary-prepare ()
  "Regenerate the current Summary snapshot without losing position."
  (interactive)
  (cond
   ((and nnus-summary--search-query
         (or (null nnus-summary--gid) (= nnus-summary--gid 0)))
    (nnus-summary-open-search nnus-summary--search-query
                              :scope nnus-summary--search-scope
                              :mode nnus-summary--mode
                              :sort nnus-summary--sort
                              :return-to nnus-summary--return-to
                              :title nnus-summary--group-name))
   ((not nnus-summary--gid)
    (user-error "No active summary group"))
   (t
    (let ((anchor nnus-summary--anchor-aid)
          (screen-row (max 0 (- nnus-summary--anchor-index
                                nnus-summary--start-index)))
          (gid nnus-summary--gid)
          (all nnus-summary--all)
          (last nnus-summary--last)
          (eph nnus-summary--ephemeral)
          (mode nnus-summary--mode)
          (sort nnus-summary--sort)
          (ret nnus-summary--return-to))
      (nnus-summary-open :group gid
                         :all all
                         :last last
                         :ephemeral eph
                         :mode mode
                         :sort sort
                         :return-to ret
                         :auto-sync nil
                         :anchor-aid anchor
                         :screen-row screen-row)))))

(defun nnus-summary-reselect-current-group (&optional all)
  "Exit and reselect the current newsgroup.
With prefix argument ALL, include read articles or prompt per
`nnus-large-newsgroup'."
  (interactive "P")
  (unless nnus-summary--gid
    (user-error "No active summary group"))
  (let* ((gid nnus-summary--gid)
         (gname nnus-summary--group-name)
         (eph nnus-summary--ephemeral)
         (ret nnus-summary--return-to)
         (sel (if all
                  (nnus-summary-resolve-selection
                   gname nnus-summary--unread 0
                   nnus-summary--total all eph)
                (list :all nnus-summary--all
                      :last nnus-summary--last))))
    (when sel
      (nnus-summary--close-daemon-view t)
      (nnus-summary-open :group gid
                         :all (plist-get sel :all)
                         :last (plist-get sel :last)
                         :ephemeral eph
                         :return-to ret))))

(defun nnus-summary-rescan-group (&optional all)
  "Adopt any pending `+N new' snapshot and rescan group from server.
With prefix argument ALL, reopen with read articles included."
  (interactive "P")
  (unless nnus-summary--gid
    (user-error "No active summary group"))
  (if all
      (nnus-summary-reselect-current-group all)
    (when nnus-summary--snap-next
      (nnus-summary--adopt-snap nnus-summary--snap-next t))
    (let* ((res (car (nnus-ipc-call
                      "sync.now"
                      (list :groups (vector nnus-summary--gid)))))
           (job (plist-get res :job)))
      (setq nnus-summary--sync-job job
            nnus-summary--status
            (when job (format "rescanning #%d..." job)))
      (nnus-window-request-refresh (current-buffer) 0.01)
      (when (and job
                 (nnus-ipc-should-wait-p t (= nnus-summary--total 0)))
        (let ((w (nnus-ipc-wait-jobs
                  job nil (format "Rescanning %s"
                                  nnus-summary--group-name))))
          (when (and (eq (plist-get w :status) 'done)
                     nnus-summary--snap-next)
            (nnus-summary--adopt-snap nnus-summary--snap-next t))))
      (message "Rescanning %s (job #%s)"
               nnus-summary--group-name (or job "-")))))

(defun nnus-summary-save-newsrc ()
  "Confirm durable state persistence in `nnusd'."
  (interactive)
  (message "All nnus group and mark state is durably persisted"))

(defun nnus-summary--exit-internal (merge-seen)
  "Close Summary view, optionally running MERGE-SEEN, and restore view."
  (setq nnus-summary--open-seq (1+ nnus-summary--open-seq)
        nnus-summary--search-seq (1+ nnus-summary--search-seq))
  (let ((ret nnus-summary--return-to)
        (exp-cfg nnus-summary--expanded-config)
        (buf (current-buffer)))
    (when (fboundp 'nnus-article-close)
      (nnus-article-close))
    (nnus-summary--close-daemon-view merge-seen)
    (when (window-configuration-p exp-cfg)
      (setq nnus-summary--expanded-config nil)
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
                       (get-buffer "*nnus-group*"))))
      (cond
       ((and (window-live-p swin)
             (window-live-p target-win)
             (not (eq swin target-win))
             (> (length (window-list nil 'no-minibuf)) 1))
        (delete-window swin)
        (select-window target-win))
       ((and (window-live-p swin) (buffer-live-p ret-buf))
        (nnus-window--assign swin ret ret-buf)
        (select-window swin))
       ((window-live-p target-win)
        (select-window target-win))))
    (when (buffer-live-p buf)
      (kill-buffer buf))
    (when (and merge-seen
               (eq ret 'group)
               (fboundp 'nnus-group--reload-from-daemon))
      (when-let* ((gbuf (get-buffer "*nnus-group*")))
        (when (buffer-live-p gbuf)
          (with-current-buffer gbuf
            (ignore-errors (nnus-group--reload-from-daemon))))))))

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
  (when-let* ((gbuf (get-buffer "*nnus-group*")))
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
  (when-let* ((gbuf (get-buffer "*nnus-group*")))
    (when (buffer-live-p gbuf)
      (pop-to-buffer gbuf)
      (condition-case nil
          (progn
            (nnus-group-prev-unread-group 1)
            (nnus-group-select-group))
        (user-error
         (message "No previous unread group"))))))

;;;; Article selection, reading, navigation, and cross-article search

(defun nnus-summary--row-at-point ()
  "Return the rendered positional row vector at point, or nil."
  (let* ((idx (nnus-summary--index-at-point))
         (rel (and idx (- idx nnus-summary--start-index))))
    (when (and rel (>= rel 0) (< rel (length nnus-summary--rows)))
      (aref nnus-summary--rows rel))))

(defun nnus-summary--apply-article-selection (aid res)
  "Sync Summary row and unread counts after `article.get' RES for AID."
  (let ((new-unread (plist-get res :unread))
        (new-mflags (plist-get res :mflags))
        (fetched (eq (plist-get res :fetched_remote) t)))
    (when (integerp new-unread)
      (setq nnus-summary--unread new-unread)
      (unless (nnus-summary--repaint-header-in-place)
        (nnus-window-request-refresh (current-buffer) 0.05)))
    (cond
     ((integerp new-mflags)
      (nnus-summary--apply-local-mflags
       (vector aid) (lambda (_old) new-mflags)))
     (fetched
      (nnus-summary--apply-local-mflags
       (vector aid)
       (lambda (old) (logior old nnus-summary--mflag-fetched)))))))

(defun nnus-summary--record-article-history (aid &optional no-history)
  "Record transition to AID in `nnus-summary--article-history'.
When NO-HISTORY is non-nil, update current article without pushing."
  (unless no-history
    (when (and nnus-summary--current-article
               (not (eql nnus-summary--current-article aid)))
      (push nnus-summary--current-article
            nnus-summary--article-history)
      (when (> (length nnus-summary--article-history) 256)
        (setcdr (nthcdr 255 nnus-summary--article-history) nil))))
  (setq nnus-summary--current-article aid))

(defun nnus-summary--article-window (&optional ensure)
  "Return the live `*nnus-article*' window, opening one if ENSURE."
  (let* ((abuf (and (boundp 'nnus-article-buffer-name)
                    (get-buffer nnus-article-buffer-name)))
         (awin (and (buffer-live-p abuf)
                    (get-buffer-window abuf t))))
    (cond
     ((window-live-p awin) awin)
     (ensure
      (when (and (not (buffer-live-p abuf))
                 (nnus-summary--aid-at-point))
        (nnus-summary-select-article))
      (setq abuf (and (boundp 'nnus-article-buffer-name)
                      (get-buffer nnus-article-buffer-name)))
      (and (buffer-live-p abuf)
           (or (get-buffer-window abuf t)
               (let ((sw (selected-window))
                     (w (nnus-window--display-in-role abuf nil)))
                 (when (window-live-p sw)
                   (select-window sw))
                 w))))
     (t nil))))

(defun nnus-summary--displayed-aid ()
  "Return the `aid' currently displayed in `*nnus-article*', or nil."
  (let ((abuf (and (boundp 'nnus-article-buffer-name)
                   (get-buffer nnus-article-buffer-name))))
    (when (buffer-live-p abuf)
      (buffer-local-value 'nnus-article--aid abuf))))

(defun nnus-summary--article-showing-current-p ()
  "Return non-nil if `*nnus-article*' has loaded the row at point."
  (let ((aid (nnus-summary--aid-at-point))
        (awin (nnus-summary--article-window nil))
        (abuf (and (boundp 'nnus-article-buffer-name)
                   (get-buffer nnus-article-buffer-name))))
    (and aid
         (window-live-p awin)
         (buffer-live-p abuf)
         (eql aid (buffer-local-value 'nnus-article--aid abuf))
         (null (buffer-local-value 'nnus-article--status abuf)))))

(defun nnus-summary-select-article
    (&optional all-headers force raw charset no-history sync on-ready)
  "Select and display the article on the current Summary line.
ALL-HEADERS selects `'all' or `'standard' headers; FORCE redisplays
even when already shown; RAW requests raw RFC 5322 source; CHARSET
overrides MIME charset decoding; NO-HISTORY skips history push; SYNC
forces synchronous fetch; ON-READY runs when article display finishes."
  (interactive)
  (require 'nnus-article)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((row (nnus-summary--row-at-point))
           (mflags (if row (nnus-summary--row-mflags row) 0))
           (fetched-p (/= (logand mflags nnus-summary--mflag-fetched)
                          0))
           (subj (and row (nnus-summary--row-subject row)))
           (already (and (not force)
                         (not raw)
                         (null all-headers)
                         (null charset)
                         (nnus-summary--article-showing-current-p))))
      (if already
          (when-let* ((abuf (get-buffer nnus-article-buffer-name)))
            (when (and (functionp on-ready)
                       (buffer-live-p abuf)
                       (null (buffer-local-value
                              'nnus-article--status abuf)))
              (funcall on-ready abuf)))
        (nnus-summary--record-article-history aid no-history)
        (nnus-article-display
         (current-buffer) aid
         :select (not force)
         :view nnus-summary--view
         :group nnus-summary--gid
         :headers all-headers
         :raw raw
         :charset charset
         :fetched-p fetched-p
         :sync sync
         :subject subj
         :on-ready on-ready))
      aid)))

(defun nnus-summary--select-step (dir pred count &optional local-unread)
  "Move via PRED in DIR by COUNT and select the landing article.
When LOCAL-UNREAD is non-nil and COUNT is 1, scan visible viewport
rows first for zero-RPC hot-cache cruise."
  (let ((found nil))
    (when (and local-unread (= (abs (or count 1)) 1)
               (> (length nnus-summary--rows) 0))
      (let* ((step (if (< (or count 1) 0) (- dir) dir))
             (n (length nnus-summary--rows))
             (rel (- nnus-summary--anchor-index
                     nnus-summary--start-index))
             (i (+ rel step)))
        (while (and (>= i 0) (< i n) (not found))
          (let ((r (aref nnus-summary--rows i)))
            (when (/= (logand (nnus-summary--row-mflags r)
                              nnus-summary--mflag-unread)
                      0)
              (setq found (+ nnus-summary--start-index i))))
          (setq i (+ i step)))
        (when found
          (nnus-summary--goto-index-in-buffer found))))
    (let ((aid (if found
                   (nnus-summary--aid-at-point)
                 (nnus-summary--step-nav dir pred (or count 1)))))
      (when aid
        (nnus-summary-select-article)
        aid))))

(defun nnus-summary-next-unread-article (&optional n)
  "Select the Nth next unread article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step 1 "unread" (or n 1) t))

(defun nnus-summary-prev-unread-article (&optional n)
  "Select the Nth previous unread article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step -1 "unread" (or n 1) t))

(defun nnus-summary-next-article (&optional n)
  "Select the Nth next article in `*nnus-summary*'."
  (interactive "p")
  (let ((step (or n 1)))
    (if (= step 0)
        (nnus-summary-select-article)
      (let ((prev nnus-summary--anchor-index))
        (nnus-summary-next-line step)
        (if (eql prev nnus-summary--anchor-index)
            (message "No more articles")
          (nnus-summary-select-article))))))

(defun nnus-summary-prev-article (&optional n)
  "Select the Nth previous article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary-next-article (- (or n 1))))

(defun nnus-summary-first-unread-article ()
  "Select the first unread article in `*nnus-summary*'."
  (interactive)
  (let ((aid (nnus-summary--step-nav 1 "first-unread" 1)))
    (when aid
      (nnus-summary-select-article)
      aid)))

(defun nnus-summary-best-unread-article ()
  "Select the highest-scoring unread article in `*nnus-summary*'."
  (interactive)
  (let ((aid (nnus-summary--step-nav 1 "best" 1)))
    (when aid
      (nnus-summary-select-article)
      aid)))

(defun nnus-summary-next-unseen-article (&optional n)
  "Select the Nth next unseen article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step 1 "unseen" (or n 1)))

(defun nnus-summary-prev-unseen-article (&optional n)
  "Select the Nth previous unseen article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step -1 "unseen" (or n 1)))

(defun nnus-summary-next-same-subject (&optional n)
  "Select the Nth next article sharing the current subject."
  (interactive "p")
  (nnus-summary--select-step 1 "subject" (or n 1)))

(defun nnus-summary-prev-same-subject (&optional n)
  "Select the Nth previous article sharing the current subject."
  (interactive "p")
  (nnus-summary--select-step -1 "subject" (or n 1)))

(defun nnus-summary--goto-aid (aid)
  "Move Summary point to AID and return non-nil when found."
  (or (nnus-summary--goto-aid-in-buffer aid)
      (let* ((page-h (nnus-summary--page-height))
             (slice (nnus-summary--fetch-and-cache
                     :anchor aid
                     :before page-h
                     :after (* 2 page-h)))
             (idx (plist-get slice :index)))
        (unless (plist-get slice :fallback)
          (nnus-summary--apply-slice-viewport
           slice (max 0 (- idx (/ page-h 3))) page-h idx)
          t))))

(defun nnus-summary-goto-article (article &optional all-headers)
  "Jump to ARTICLE (number, negative `aid', or Message-ID) and display.
With prefix argument ALL-HEADERS, show all RFC 5322 headers."
  (interactive
   (list (read-string "Article number or Message-ID: ")
         current-prefix-arg))
  (let ((spec (string-trim (if (stringp article)
                               article
                             (format "%s" article)))))
    (when (string-empty-p spec)
      (user-error "Article specification must not be empty"))
    (if (string-match-p "\\`-?[0-9]+\\'" spec)
        (progn
          (nnus-summary-goto-subject (string-to-number spec))
          (nnus-summary-select-article
           (if all-headers 'all nil) t))
      (nnus-summary-refer-article spec))))

;;;; Ancestor, references, thread, and Message-ID referral

(defun nnus-summary--unhex-message-id (str)
  "Decode `%XX' hex escapes in STR when no `@' sign is present."
  (if (string-match-p "@" str)
      str
    (replace-regexp-in-string
     "%\\([0-9A-Fa-f][0-9A-Fa-f]\\)"
     (lambda (m)
       (char-to-string (string-to-number (match-string 1 m) 16)))
     str t t)))

(defun nnus-summary--normalize-message-id (message-id)
  "Normalize MESSAGE-ID into bracketed `<id>' form or signal an error."
  (let* ((raw (string-trim (or message-id "")))
         (no-scheme (if (string-match "\\`[Nn][Ee][Ww][Ss]:" raw)
                        (substring raw (match-end 0))
                      raw))
         (unhex (nnus-summary--unhex-message-id no-scheme))
         (bare (string-trim unhex "[ \t\r\n<]+" "[ \t\r\n>]+")))
    (when (or (string-empty-p bare)
              (string-match-p "[ \t\r\n]" bare))
      (user-error "Invalid Message-ID: %s" (or message-id "")))
    (concat "<" bare ">")))

(defun nnus-summary--adopt-snap-at-aid (next-snap target-aid)
  "Adopt NEXT-SNAP and jump directly to TARGET-AID in one slice fetch."
  (let ((page-h (nnus-summary--page-height)))
    (setq nnus-summary--snap next-snap
          nnus-summary--snap-next nil
          nnus-summary--pending-new 0
          nnus-summary--window-cache nil
          nnus-summary--rows-widget nil
          nnus-summary--footer-widget nil)
    (let* ((slice (nnus-summary--fetch-and-cache
                   :anchor target-aid
                   :before page-h
                   :after (* 2 page-h)))
           (idx (plist-get slice :index))
           (start (max 0 (- idx (/ page-h 3)))))
      (nnus-summary--apply-slice-viewport slice start page-h idx)
      (not (plist-get slice :fallback)))))

(defun nnus-summary--clear-refer-status ()
  "Clear any active `referring' header status badge."
  (when (and nnus-summary--status
             (string-prefix-p "referring #" nnus-summary--status))
    (setq nnus-summary--status nil)
    (unless (nnus-summary--repaint-header-in-place)
      (nnus-window-request-refresh (current-buffer)))))

(defun nnus-summary--apply-refer-outcome (mode payload select-p)
  "Apply `article.refer' PAYLOAD for MODE in the active Summary buffer.
When SELECT-P is non-nil, jump to `:target_aid' and display it."
  (nnus-summary--clear-refer-status)
  (let ((err (plist-get payload :error))
        (snap (plist-get payload :snap))
        (aids (or (plist-get payload :aids) []))
        (target (plist-get payload :target_aid))
        (referred (or (plist-get payload :referred) 0))
        (absent (or (plist-get payload :marked_absent) 0))
        (skipped (or (plist-get payload :skipped_cooldown) 0))
        (trunc (eq (plist-get payload :truncated) t))
        (rem-abs (eq (plist-get payload :remote_absent) t)))
    (cond
     (err
      (message "Referral failed: %s" err)
      nil)
     (t
      (when (and (integerp snap)
                 (not (eql snap nnus-summary--snap)))
        (if (and select-p (integerp target))
            (nnus-summary--adopt-snap-at-aid snap target)
          (nnus-summary--adopt-snap snap t)))
      (if select-p
          (cond
           ((integerp target)
            (when (nnus-summary--goto-aid target)
              (nnus-summary-select-article))
            (when rem-abs
              (message
               "Referred article %d (older ancestor unavailable)"
               target))
            target)
           ((or rem-abs (> (+ absent skipped) 0))
            (message "Article unavailable on server (430)")
            nil)
           (t
            (message "%s" (if (equal mode "parent")
                              "No parent article"
                            "No such article"))
            nil))
        (let* ((count (length aids))
               (missing (+ absent skipped))
               (extra
                (concat
                 (if (> referred 0)
                     (format ", %d fetched" referred)
                   "")
                 (if (> missing 0)
                     (format ", %d unavailable" missing)
                   "")
                 (if trunc ", truncated" ""))))
          (cond
           ((and (equal mode "references") (= count 0) (> missing 0))
            (message "Referenced articles unavailable on server (430)"))
           ((and (equal mode "references") (= count 0))
            (message "No referenced articles"))
           ((equal mode "references")
            (message "Referred %d referenced article%s%s"
                     count (if (= count 1) "" "s") extra))
           (t
            (message "Referred thread (%d article%s%s)"
                     count (if (= count 1) "" "s") extra)))
          aids))))))

(defun nnus-summary--run-refer (mode params select-p label)
  "Invoke `article.refer' for MODE with PARAMS without blocking Emacs.
SELECT-P requests jumping to and displaying `:target_aid'.  LABEL
describes the operation in status messages."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let ((res (car (nnus-ipc-call "article.refer" params))))
    (if (eq (plist-get res :done) t)
        (nnus-summary--apply-refer-outcome mode res select-p)
      (let ((job (plist-get res :job))
            (vid nnus-summary--view))
        (setq nnus-summary--refer-pending
              (list :job job :view vid :mode mode
                    :select-p select-p :event nil)
              nnus-summary--status
              (format "referring #%d..." job))
        (unless (nnus-summary--repaint-header-in-place)
          (nnus-window-request-refresh (current-buffer)))
        (if (nnus-ipc-should-wait-p t nil)
            (progn
              (nnus-ipc-wait-jobs job nil label)
              (when (and nnus-summary--refer-pending
                         (eql (plist-get nnus-summary--refer-pending
                                         :job)
                              job)
                         (plist-get nnus-summary--refer-pending :event))
                (let ((ev (plist-get nnus-summary--refer-pending
                                     :event)))
                  (setq nnus-summary--refer-pending nil)
                  (nnus-summary--apply-refer-outcome
                   mode ev select-p))))
          (message "%s (job #%d)..." label job)
          job)))))

;;;###autoload
(defun nnus-summary-refer-parent-article (&optional n)
  "Refer and select the parent of the current article (`^', `A ^').
With positive numeric argument N, refer parent N times.  With
negative numeric argument -N, jump directly to the |N|-th ancestor."
  (interactive "p")
  (let ((aid (nnus-summary--aid-at-point))
        (depth (if (or (null n) (= n 0)) 1 n)))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "parent"
     (list :mode "parent"
           :aid aid
           :depth depth
           :view nnus-summary--view)
     t "Referring parent article")))

;;;###autoload
(defun nnus-summary-refer-references ()
  "Fetch all articles listed in the current article's References (`A R')."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "references"
     (list :mode "references"
           :aid aid
           :view nnus-summary--view)
     nil "Referring referenced articles")))

;;;###autoload
(defun nnus-summary-refer-thread (&optional limit)
  "Fetch all articles in the current thread (`A T').
Numeric prefix LIMIT overrides `nnus-refer-thread-limit'.  A
non-numeric prefix argument (`C-u A T') toggles server-wide
cross-group lookup relative to `nnus-refer-thread-use-search'."
  (interactive "P")
  (let* ((aid (nnus-summary--aid-at-point))
         (toggle-p (and limit (not (numberp limit))))
         (server-wide (if toggle-p
                          (not nnus-refer-thread-use-search)
                        nnus-refer-thread-use-search))
         (eff-limit
          (cond
           ((numberp limit) (max 1 limit))
           ((integerp nnus-refer-thread-limit)
            (max 1 nnus-refer-thread-limit))
           (t 50000))))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "thread"
     (list :mode "thread"
           :aid aid
           :limit eff-limit
           :server_wide (if server-wide t :false)
           :view nnus-summary--view)
     nil "Referring thread")))

;;;###autoload
(defun nnus-summary-refer-article (message-id)
  "Fetch and select the article identified by MESSAGE-ID (`M-^')."
  (interactive "sMessage-ID: ")
  (let ((mid (nnus-summary--normalize-message-id message-id)))
    (nnus-summary--run-refer
     "mid"
     (list :mode "mid"
           :mid mid
           :view nnus-summary--view)
     t (format "Referring %s" mid))))

(defun nnus-summary-goto-last-article ()
  "Jump to and display the previously selected article."
  (interactive)
  (let ((prev (pop nnus-summary--article-history)))
    (unless prev
      (user-error "No previous article in history"))
    (unless (nnus-summary--goto-aid prev)
      (user-error "Previous article %d is not in current view" prev))
    (nnus-summary-select-article)))

(defun nnus-summary-pop-article (&optional n)
  "Pop N articles off reading history and display the target article."
  (interactive "p")
  (let ((count (max 1 (or n 1)))
        (target nil))
    (dotimes (_ count)
      (when nnus-summary--article-history
        (setq target (pop nnus-summary--article-history))))
    (unless target
      (user-error "Article history is empty"))
    (unless (nnus-summary--goto-aid target)
      (user-error "History article %d is not in current view" target))
    (nnus-summary-select-article nil nil nil nil t)))

(defun nnus-summary-kill-same-subject-and-select (&optional unmark)
  "Mark articles with the same subject as read and select next unread.
With positive UNMARK, clear marks; with negative UNMARK, tick them."
  (interactive "P")
  (nnus-summary-kill-same-subject unmark)
  (when (and (null unmark) (nnus-summary--aid-at-point))
    (nnus-summary-select-article)))

(defun nnus-summary-next-page (&optional lines circular stop)
  "Show next page of the selected article, or select the next unread.
If the current Summary line is not yet displayed, select it first.
Optional numeric LINES scrolls that many lines instead of a page.
CIRCULAR wraps to the start of the article; STOP halts at end."
  (interactive "P")
  (unless (nnus-summary--aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t))
          (at-end nil))
      (when (window-live-p awin)
        (with-selected-window awin
          (if (pos-visible-in-window-p (point-max))
              (setq at-end t)
            (condition-case nil
                (if lines
                    (scroll-up (prefix-numeric-value lines))
                  (scroll-up-command))
              (end-of-buffer (setq at-end t))))))
      (when at-end
        (cond
         ((or stop nnus-summary-stop-at-end-of-message)
          (message "End of message"))
         (circular
          (nnus-summary-beginning-of-article))
         ((or lines (not nnus-paging-select-next)
              (not nnus-auto-select-next))
          (message "End of message"))
         ((eq nnus-summary-goto-unread 'never)
          (nnus-summary-next-article 1))
         (t
          (nnus-summary-next-unread-article 1)))))))

(defun nnus-summary-prev-page (&optional lines move)
  "Show previous page of the selected article (or scroll LINES down).
When MOVE is non-nil and at the start of the article, select previous
unread article."
  (interactive "P")
  (unless (nnus-summary--aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t))
          (at-top nil))
      (when (window-live-p awin)
        (with-selected-window awin
          (if (pos-visible-in-window-p (point-min))
              (setq at-top t)
            (condition-case nil
                (if lines
                    (scroll-down (prefix-numeric-value lines))
                  (scroll-down-command))
              (beginning-of-buffer (setq at-top t))))))
      (when at-top
        (if move
            (nnus-summary-prev-unread-article 1)
          (message "Beginning of message"))))))

(defun nnus-summary-scroll-up (lines)
  "Scroll the current article up LINES lines (default 1).
If no article is selected, select the current Summary article first."
  (interactive "p")
  (unless (nnus-summary--aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t)))
      (when (window-live-p awin)
        (with-selected-window awin
          (condition-case nil
              (scroll-up (or lines 1))
            (end-of-buffer (message "End of message"))))))))

(defun nnus-summary-scroll-down (lines)
  "Scroll the current article down LINES lines (default 1)."
  (interactive "p")
  (nnus-summary-scroll-up (- (or lines 1))))

(defun nnus-summary-beginning-of-article ()
  "Scroll the displayed article to its beginning."
  (interactive)
  (let ((awin (nnus-summary--article-window t)))
    (when (window-live-p awin)
      (with-selected-window awin
        (goto-char (point-min))
        (set-window-start awin (point-min))))))

(defun nnus-summary-end-of-article ()
  "Scroll the displayed article to its end."
  (interactive)
  (let ((awin (nnus-summary--article-window t)))
    (when (window-live-p awin)
      (with-selected-window awin
        (goto-char (point-max))
        (recenter -1)))))

(defun nnus-summary-show-article (&optional arg)
  "Force redisplay of the current article in `*nnus-article*'.
Resets any transient washing toggles.  With numeric prefix ARG,
prompt for a charset override.  With a single prefix argument,
display all headers without folding; with a double prefix argument,
display raw RFC 5322 source."
  (interactive "P")
  (require 'nnus-article)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((row (nnus-summary--row-at-point))
           (mflags (if row (nnus-summary--row-mflags row) 0))
           (fetched-p (/= (logand mflags nnus-summary--mflag-fetched)
                          0)))
      (cond
       ((integerp arg)
        (let ((cs (nnus-article--read-charset "Charset override: ")))
          (nnus-article-display
           (current-buffer) aid
           :select nil
           :view nnus-summary--view
           :group nnus-summary--gid
           :charset cs
           :reset-wash t
           :fetched-p fetched-p)))
       ((and (consp arg) (>= (car arg) 16))
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary--view
         :group nnus-summary--gid
         :headers 'all
         :raw t
         :reset-wash t
         :fetched-p fetched-p))
       (arg
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary--view
         :group nnus-summary--gid
         :headers 'all
         :quote-fold :false
         :reset-wash t
         :fetched-p fetched-p))
       (t
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary--view
         :group nnus-summary--gid
         :headers (if nnus-article-verbose-headers 'all 'standard)
         :reset-wash t
         :fetched-p fetched-p))))))

(defun nnus-summary-toggle-header (&optional arg)
  "Toggle between standard and full RFC 5322 headers in Article.
Positive ARG forces full headers; negative ARG forces standard."
  (interactive "P")
  (require 'nnus-article)
  (let* ((abuf (get-buffer nnus-article-buffer-name))
         (cur (if (buffer-live-p abuf)
                  (buffer-local-value 'nnus-article--headers-mode abuf)
                (if nnus-article-verbose-headers 'all 'standard)))
         (next (cond
                ((and (integerp arg) (> arg 0)) 'all)
                ((and (integerp arg) (< arg 0)) 'standard)
                ((eq cur 'all) 'standard)
                (t 'all))))
    (nnus-article--apply-headers-mode next)
    (message "Article headers: %s" next)))

(defun nnus-summary-verbose-headers (&optional arg)
  "Toggle permanent full RFC 5322 header display (`W v').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (require 'nnus-article)
  (let ((next (cond
               ((null arg) (not nnus-article-verbose-headers))
               ((eq arg '-) nil)
               ((and (integerp arg) (<= arg 0)) nil)
               (t t))))
    (setq nnus-article-verbose-headers next)
    (when (or (nnus-summary--aid-at-point)
              (get-buffer nnus-article-buffer-name))
      (nnus-article--apply-headers-mode (if next 'all 'standard)))
    (message "Permanent verbose headers: %s" (if next "on" "off"))
    next))

(defun nnus-summary-caesar-message (&optional arg)
  "Rotate the current article with a Caesar cipher.
Defaults to ROT13; optional numeric prefix ARG sets the shift."
  (interactive "P")
  (require 'nnus-article)
  (nnus-article--apply-caesar arg))

(defun nnus-summary-idna-message (&optional arg)
  "Toggle decoding IDNA (`xn--') domains in current article (`W i').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (require 'nnus-article)
  (nnus-article--toggle-wash-bool :idna "IDNA decode" arg))

(defun nnus-summary-morse-message (&optional arg)
  "Toggle decoding Morse code in the current article (`W m').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (require 'nnus-article)
  (nnus-article--toggle-wash-bool :morse "Morse decode" arg))

(defun nnus-summary-stop-page-breaking (&optional arg)
  "Toggle removing form-feed page breaks (`W l').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (require 'nnus-article)
  (nnus-article--toggle-wash-bool
   :stop_page_break "Stop page breaking" arg))

(defun nnus-summary-select-article-buffer ()
  "Display the current article and select the `*nnus-article*' window."
  (interactive)
  (unless (nnus-summary--article-showing-current-p)
    (nnus-summary-select-article))
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (select-window awin)))

(defun nnus-summary-isearch-article (&optional regexp-p)
  "Run incremental forward search inside `*nnus-article*'.
With prefix argument REGEXP-P, use `isearch-forward-regexp'."
  (interactive "P")
  (nnus-summary-select-article-buffer)
  (if regexp-p
      (isearch-forward-regexp)
    (isearch-forward)))

(defun nnus-summary--reply-matches-regexp-p (res blob regexp)
  "Return non-nil when `article.get' RES and BLOB match REGEXP."
  (let ((hit nil))
    (seq-doseq (hdr (or (plist-get res :headers) []))
      (when (and (not hit)
                 (vectorp hdr)
                 (>= (length hdr) 2)
                 (or (string-match-p regexp (aref hdr 0))
                     (string-match-p regexp (aref hdr 1))))
        (setq hit t)))
    (unless hit
      (seq-doseq (part (or (plist-get res :parts) []))
        (unless hit
          (let ((kind (plist-get part :kind))
                (file (plist-get part :file))
                (slice (plist-get part :blob)))
            (unless (member kind '("image" "attachment"))
              (let ((txt
                     (cond
                      ((and (stringp file) (file-readable-p file))
                       (with-temp-buffer
                         (let ((coding-system-for-read 'utf-8-unix))
                           (insert-file-contents file))
                         (buffer-substring-no-properties
                          (point-min) (point-max))))
                      ((and (vectorp slice) (= (length slice) 2))
                       (let ((off (aref slice 0))
                             (len (aref slice 1)))
                         (if (<= (+ off len) (string-bytes blob))
                             (decode-coding-string
                              (substring blob off (+ off len))
                              'utf-8-unix)
                           "")))
                      (t ""))))
                (when (string-match-p regexp txt)
                  (setq hit t))))))))
    hit))

(defun nnus-summary--article-matches-regexp-p (aid regexp)
  "Return non-nil when article AID headers or text match REGEXP."
  (condition-case nil
      (let ((reply (nnus-ipc-call
                    "article.get"
                    (list :aid aid
                          :headers "all"
                          :select :false
                          :fetch t))))
        (nnus-summary--reply-matches-regexp-p
         (car reply) (cdr reply) regexp))
    (nnus-ipc-rpc-error nil)))

(defun nnus-summary--finish-search-hit (found-idx regexp)
  "Jump to FOUND-IDX, display article, and recenter REGEXP match."
  (setq nnus-summary--status nil)
  (unless (nnus-summary--goto-index-in-buffer found-idx)
    (nnus-summary--show-index
     found-idx (/ (nnus-summary--page-height) 3)))
  (nnus-summary-select-article nil t nil nil nil t)
  (when-let* ((awin (nnus-summary--article-window nil)))
    (with-selected-window awin
      (goto-char (point-min))
      (when (re-search-forward regexp nil t)
        (goto-char (match-beginning 0))
        (recenter))))
  (message "Matched %s at row %d" regexp (1+ found-idx)))

(defun nnus-summary--search-step-async
    (buf seq regexp dir idx total slice-start slice-rows)
  "Continue chained async article search in BUF for REGEXP at IDX.
Walks in direction DIR across TOTAL articles using SLICE-START and
SLICE-ROWS, aborting cleanly when BUF dies or SEQ no longer matches
`nnus-summary--search-seq'."
  (when (and (buffer-live-p buf)
             (eql seq (buffer-local-value
                       'nnus-summary--search-seq buf)))
    (with-current-buffer buf
      (cond
       ((or (< idx 0) (>= idx total) (null nnus-summary--view))
        (setq nnus-summary--status nil)
        (nnus-window-request-refresh buf 0.01)
        (message "No %s article matching %s"
                 (if (< dir 0) "previous" "next") regexp))
       ((not (and (>= idx slice-start)
                  (< idx (+ slice-start (length slice-rows)))))
        (let* ((before (if (< dir 0) 48 0))
               (after (if (> dir 0) 48 0))
               (params (list :view nnus-summary--view
                             :snap nnus-summary--snap
                             :prev_index idx
                             :before before
                             :after after)))
          (when nnus-summary--anchor-aid
            (setq params (plist-put params :anchor
                                    nnus-summary--anchor-aid)))
          (nnus-ipc-call-async
           "view.window" params
           (lambda (sl _blob)
             (nnus-summary--search-step-async
              buf seq regexp dir idx total
              (or (plist-get sl :start_index) 0)
              (or (plist-get sl :rows) [])))
           (lambda (_err)
             (when (and (buffer-live-p buf)
                        (eql seq (buffer-local-value
                                  'nnus-summary--search-seq buf)))
               (with-current-buffer buf
                 (setq nnus-summary--status nil)
                 (nnus-window-request-refresh buf 0.01)
                 (message "Article search stopped")))))))
       (t
        (let* ((rel (- idx slice-start))
               (aid (and (>= rel 0)
                         (< rel (length slice-rows))
                         (nnus-summary--row-aid
                          (aref slice-rows rel)))))
          (if (not aid)
              (nnus-summary--search-step-async
               buf seq regexp dir (+ idx dir) total
               slice-start slice-rows)
            (setq nnus-summary--status
                  (format "searching %d/%d..." (1+ idx) total))
            (nnus-window-request-refresh buf 0.05)
            (nnus-ipc-call-async
             "article.get"
             (list :aid aid
                   :headers "all"
                   :select :false
                   :fetch t)
             (lambda (res blob)
               (when (and (buffer-live-p buf)
                          (eql seq (buffer-local-value
                                    'nnus-summary--search-seq buf)))
                 (with-current-buffer buf
                   (if (nnus-summary--reply-matches-regexp-p
                        res blob regexp)
                       (nnus-summary--finish-search-hit idx regexp)
                     (nnus-summary--search-step-async
                      buf seq regexp dir (+ idx dir) total
                      slice-start slice-rows)))))
             (lambda (_err)
               (nnus-summary--search-step-async
                buf seq regexp dir (+ idx dir) total
                slice-start slice-rows))))))))))

(defun nnus-summary-search-article-forward (regexp &optional backward)
  "Search forward across Summary articles for REGEXP and select match.
When BACKWARD is non-nil, search backward instead."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Search articles backward (regexp): "
            "Search articles forward (regexp): ")
          nil nil nnus-summary--last-search-regexp)
         current-prefix-arg))
  (when (string-empty-p regexp)
    (user-error "Search regexp must not be empty"))
  (setq nnus-summary--last-search-regexp regexp
        nnus-summary--search-seq (1+ nnus-summary--search-seq))
  (let* ((dir (if backward -1 1))
         (total nnus-summary--total)
         (cur (or (nnus-summary--index-at-point)
                  nnus-summary--anchor-index))
         (idx (+ cur dir))
         (sync-p (and (fboundp 'nnus-ipc-should-wait-p)
                      (nnus-ipc-should-wait-p t nil))))
    (if (not sync-p)
        (progn
          (nnus-summary--search-step-async
           (current-buffer) nnus-summary--search-seq regexp dir idx
           total nnus-summary--start-index nnus-summary--rows)
          (message "Searching articles %s for %s..."
                   (if backward "backward" "forward") regexp))
      (let ((found-idx nil)
            (slice-start -1)
            (slice-rows []))
        (with-local-quit
          (while (and (>= idx 0) (< idx total) (not found-idx))
            (unless (and (>= idx slice-start)
                         (< idx (+ slice-start (length slice-rows))))
              (let* ((before (if (< dir 0) 48 0))
                     (after (if (> dir 0) 48 0))
                     (sl (nnus-summary--fetch-and-cache
                          :anchor nnus-summary--anchor-aid
                          :prev-index idx
                          :before before
                          :after after)))
                (setq slice-start (or (plist-get sl :start_index) 0)
                      slice-rows (or (plist-get sl :rows) []))))
            (let ((rel (- idx slice-start)))
              (when (and (>= rel 0) (< rel (length slice-rows)))
                (let ((aid (nnus-summary--row-aid
                            (aref slice-rows rel))))
                  (when (nnus-summary--article-matches-regexp-p
                         aid regexp)
                    (setq found-idx idx)))))
            (setq idx (+ idx dir))))
        (if found-idx
            (nnus-summary--finish-search-hit found-idx regexp)
          (message "No %s article matching %s"
                   (if backward "previous" "next") regexp))))))

(defun nnus-summary-search-article-backward (regexp)
  "Search backward across Summary articles for REGEXP."
  (interactive
   (list (read-string "Search articles backward (regexp): "
                      nil nil nnus-summary--last-search-regexp)))
  (nnus-summary-search-article-forward regexp t))

(defun nnus-summary-repeat-search-article-forward ()
  "Repeat the previous forward article regexp search."
  (interactive)
  (unless nnus-summary--last-search-regexp
    (user-error "No previous article search"))
  (nnus-summary-search-article-forward
   nnus-summary--last-search-regexp nil))

(defun nnus-summary-repeat-search-article-backward ()
  "Repeat the previous backward article regexp search."
  (interactive)
  (unless nnus-summary--last-search-regexp
    (user-error "No previous article search"))
  (nnus-summary-search-article-forward
   nnus-summary--last-search-regexp t))

(defun nnus-summary--pick-and-browse-url (secondary)
  "Collect URLs in `*nnus-article*' and open the chosen one.
With SECONDARY non-nil, use `browse-url-secondary-browser-function'."
  (let ((urls (nnus-article-collect-urls)))
    (if (null urls)
        (message "No URLs found in current article")
      (let ((url (if (= (length urls) 1)
                     (car urls)
                   (completing-read "Browse URL: " urls nil t nil nil
                                    (car urls)))))
        (if secondary
            (funcall browse-url-secondary-browser-function url)
          (browse-url url))))))

(defun nnus-summary-browse-url (&optional secondary)
  "Scan the displayed article for URLs and browse the chosen link.
With prefix argument SECONDARY, open with
`browse-url-secondary-browser-function'."
  (interactive "P")
  (require 'nnus-article)
  (if (nnus-summary--article-showing-current-p)
      (nnus-summary--pick-and-browse-url secondary)
    (nnus-summary-select-article
     nil nil nil nil nil nil
     (lambda (_buf)
       (nnus-summary--pick-and-browse-url secondary)))))

(defun nnus-summary-toggle-display-buttonized ()
  "Toggle clickable URL and fold buttons in `*nnus-article*'."
  (interactive)
  (require 'nnus-article)
  (setq nnus-article-display-buttonized
        (not nnus-article-display-buttonized))
  (when-let* ((abuf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p abuf)
      (with-current-buffer abuf
        (setq nnus-article--buttonize-body
              nnus-article-display-buttonized))
      (nnus-article--refresh-buffer abuf t)))
  (message "Article buttonizing %s"
           (if nnus-article-display-buttonized "enabled" "disabled")))

(defun nnus-summary-button-forward (&optional n)
  "Move point in `*nnus-article*' to the Nth next button."
  (interactive "p")
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (with-selected-window awin
      (forward-button (or n 1) t))))

(defun nnus-summary-button-backward (&optional n)
  "Move point in `*nnus-article*' to the Nth previous button."
  (interactive "p")
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (with-selected-window awin
      (backward-button (or n 1) t))))

(defun nnus-mouse-pick-article (event)
  "Select the Summary article clicked by mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (select-window win)
      (when (integerp pos)
        (goto-char pos)
        (beginning-of-line)
        (let ((aid (nnus-summary--aid-at-point))
              (idx (nnus-summary--index-at-point)))
          (when aid
            (setq nnus-summary--anchor-aid aid
                  nnus-summary--anchor-index (or idx 0))
            (nnus-summary-select-article)))))))

;;;; Marking, Process/Prefix (`#`), and Catch-up commands

(defun nnus-summary--region-aids (beg end)
  "Return `[START-AID END-AID]' for Summary region BEG..END, or nil."
  (save-excursion
    (let ((lo (min beg end))
          (hi (max beg end))
          (a1 nil)
          (a2 nil))
      (goto-char lo)
      (beginning-of-line)
      (setq a1 (nnus-summary--aid-at-point))
      (unless a1
        (when-let* ((first (nnus-summary--first-row-pos)))
          (when (<= first hi)
            (goto-char first)
            (setq a1 (nnus-summary--aid-at-point)))))
      (goto-char hi)
      (when (and (> hi lo) (bolp))
        (forward-line -1))
      (beginning-of-line)
      (setq a2 (nnus-summary--aid-at-point))
      (unless a2
        (let ((n (length nnus-summary--rows)))
          (when (> n 0)
            (setq a2 (nnus-summary--row-aid
                      (aref nnus-summary--rows (1- n)))))))
      (when (and a1 a2)
        (vector a1 a2)))))

(defun nnus-summary--move-after-mark (dir goto-unread-p)
  "Move point in DIR (`1' or `-1') after a mark command.
When GOTO-UNREAD-P is non-nil and `nnus-summary-goto-unread' permits,
jump to the next/previous unread article; otherwise move one row."
  (let ((want-unread (and goto-unread-p
                          nnus-summary-goto-unread
                          (not (eq nnus-summary-goto-unread 'never)))))
    (if want-unread
        (let* ((n (length nnus-summary--rows))
               (rel (- nnus-summary--anchor-index
                       nnus-summary--start-index))
               (hit nil)
               (i (+ rel dir)))
          ;; Fast local scan within current viewport before RPC.
          (while (and (>= i 0) (< i n) (not hit))
            (when (/= (logand (nnus-summary--row-mflags
                               (aref nnus-summary--rows i))
                              nnus-summary--mflag-unread)
                      0)
              (setq hit (+ nnus-summary--start-index i)))
            (setq i (+ i dir)))
          (if hit
              (nnus-summary--goto-index-in-buffer hit)
            (nnus-summary--step-nav dir "unread" 1)))
      (nnus-summary-next-line dir))))

(defun nnus-summary--apply-marks-rpc
    (op targets &optional scope include-protected unread-only)
  "Call `marks.apply' for OP and TARGETS, syncing local rows and header.
SCOPE, INCLUDE-PROTECTED, and UNREAD-ONLY pass optional RPC modifiers.
Returns the daemon response plist."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary--view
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
           (prev-pcount nnus-summary--process-count))
      (when (integerp unread)
        (setq nnus-summary--unread unread))
      (when (integerp pcount)
        (setq nnus-summary--process-count pcount))
      (if (and (> prev-pcount 0) (eql nnus-summary--process-count 0))
          ;; Process marks were consumed onto stack: drop `#` bits too.
          (nnus-summary--apply-local-mflags
           resolved
           (lambda (mf)
             (logand (nnus-summary--mflags-for-op mf op)
                     (lognot nnus-summary--mflag-processable))))
        (nnus-summary--apply-local-mflags
         resolved
         (lambda (mf) (nnus-summary--mflags-for-op mf op))))
      (unless (nnus-summary--repaint-header-in-place)
        (nnus-summary--refresh-buffer (current-buffer))
        (nnus-summary--goto-index-in-buffer
         nnus-summary--anchor-index))
      (when (/= prev-pcount nnus-summary--process-count)
        (nnus-summary--repaint-footer-in-place))
      res)))

(defun nnus-summary--mark-forward (n op goto-unread-p)
  "Mark N articles forward (or backward if negative) with OP.
GOTO-UNREAD-P controls advancing to the next unread article."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let ((aid (nnus-summary--aid-at-point))
        (count (or n 1)))
    (unless aid
      (user-error "No article on current line"))
    (when (/= count 0)
      (let* ((dir (if (< count 0) -1 1))
             (abs-n (abs count))
             (res (nnus-summary--apply-marks-rpc
                   op (list :n count :current aid)))
             (done (length (or (plist-get res :resolved) []))))
        (when (> done 1)
          (nnus-summary-next-line (* dir (1- done))))
        (nnus-summary--move-after-mark dir goto-unread-p)
        (when (< done abs-n)
          (message "No more articles"))
        (- abs-n done)))))

(defun nnus-summary-mark-as-read-forward (&optional n)
  "Mark N articles as read forwards (backwards if N is negative)."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "read" t))

(defun nnus-summary-mark-as-read-backward (&optional n)
  "Mark N articles as read backwards."
  (interactive "p")
  (nnus-summary--mark-forward (- (or n 1)) "read" t))

(defun nnus-summary-tick-article-forward (&optional n)
  "Tick N articles forwards (backwards if N is negative)."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "tick" nil))

(defun nnus-summary-tick-article-backward (&optional n)
  "Tick N articles backwards."
  (interactive "p")
  (nnus-summary--mark-forward (- (or n 1)) "tick" nil))

(defun nnus-summary-mark-as-dormant (&optional n)
  "Mark N articles forward as dormant (backward if N is negative)."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "dormant" nil))

(defun nnus-summary-mark-as-expirable (&optional n)
  "Mark N articles forward as expirable (backward if N is negative)."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "expirable" t))

(defun nnus-summary-clear-mark-forward (&optional n)
  "Clear primary marks from N articles forward (backward if negative)."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "clear" nil))

(defun nnus-summary-clear-mark-backward (&optional n)
  "Clear primary marks from N articles backward."
  (interactive "p")
  (nnus-summary--mark-forward (- (or n 1)) "clear" nil))

(defun nnus-summary-mark-region-as-read (beg end &optional all)
  "Mark unread articles in region BEG..END as read.
With prefix argument ALL, also mark ticked and dormant articles."
  (interactive "r\nP")
  (let ((reg (nnus-summary--region-aids beg end)))
    (unless reg
      (user-error "No articles in region"))
    (let* ((res (nnus-summary--apply-marks-rpc
                 "read" (list :region reg) nil (and all t) t))
           (cnt (length (or (plist-get res :resolved) []))))
      (deactivate-mark)
      (message "Marked %d article%s as read"
               cnt (if (= cnt 1) "" "s")))))

(defun nnus-summary-kill-same-subject (&optional unmark)
  "Mark articles with the same normalized subject as read.
With positive prefix UNMARK, clear their primary marks instead.
With negative prefix UNMARK, tick them instead."
  (interactive "P")
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((num (and unmark (prefix-numeric-value unmark)))
           (op (cond
                ((null num) "read")
                ((< num 0) "tick")
                (t "clear")))
           (res (nnus-summary--apply-marks-rpc
                 op (list :current aid) "same-subject"))
           (cnt (length (or (plist-get res :resolved) []))))
      (when (null unmark)
        (nnus-summary--move-after-mark 1 t))
      (message "%d articles are marked as %s"
               cnt (pcase op
                     ("tick" "ticked")
                     ("clear" "unread")
                     (_ "read"))))))

;;;; `M M <mark> <move>' precision marking matrix (25 commands)

(defun nnus-summary--put-mark (op move)
  "Mark current article with OP and perform cursor MOVE.
MOVE is one of `stay', `next', `next-unread', `prev', `prev-unread'."
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary--apply-marks-rpc op (list :current aid))
    (pcase move
      ('next (nnus-summary-next-line 1))
      ('prev (nnus-summary-previous-line 1))
      ('next-unread (nnus-summary--move-after-mark 1 t))
      ('prev-unread (nnus-summary--move-after-mark -1 t))
      (_ nil))))

(defun nnus-summary-put-mark-as-read ()
  "Mark the current article as read without moving."
  (interactive)
  (nnus-summary--put-mark "read" 'stay))

(defun nnus-summary-put-mark-as-read-next ()
  "Mark the current article as read and move to the next article."
  (interactive)
  (nnus-summary--put-mark "read" 'next))

(defun nnus-summary-put-mark-as-read-next-unread ()
  "Mark the current article as read and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "read" 'next-unread))

(defun nnus-summary-put-mark-as-read-prev ()
  "Mark the current article as read and move to the previous article."
  (interactive)
  (nnus-summary--put-mark "read" 'prev))

(defun nnus-summary-put-mark-as-read-prev-unread ()
  "Mark the current article as read and move to the previous unread."
  (interactive)
  (nnus-summary--put-mark "read" 'prev-unread))

(defun nnus-summary-put-mark-as-unread ()
  "Mark the current article as unread without moving."
  (interactive)
  (nnus-summary--put-mark "clear" 'stay))

(defun nnus-summary-put-mark-as-unread-next ()
  "Mark the current article as unread and move to the next article."
  (interactive)
  (nnus-summary--put-mark "clear" 'next))

(defun nnus-summary-put-mark-as-unread-next-unread ()
  "Mark the current article as unread and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "clear" 'next-unread))

(defun nnus-summary-put-mark-as-unread-prev ()
  "Mark the current article as unread and move to the previous row."
  (interactive)
  (nnus-summary--put-mark "clear" 'prev))

(defun nnus-summary-put-mark-as-unread-prev-unread ()
  "Mark the current article as unread and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "clear" 'prev-unread))

(defun nnus-summary-put-mark-as-ticked ()
  "Mark the current article as ticked without moving."
  (interactive)
  (nnus-summary--put-mark "tick" 'stay))

(defun nnus-summary-put-mark-as-ticked-next ()
  "Mark the current article as ticked and move to the next article."
  (interactive)
  (nnus-summary--put-mark "tick" 'next))

(defun nnus-summary-put-mark-as-ticked-next-unread ()
  "Mark the current article as ticked and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "tick" 'next-unread))

(defun nnus-summary-put-mark-as-ticked-prev ()
  "Mark the current article as ticked and move to the previous row."
  (interactive)
  (nnus-summary--put-mark "tick" 'prev))

(defun nnus-summary-put-mark-as-ticked-prev-unread ()
  "Mark the current article as ticked and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "tick" 'prev-unread))

(defun nnus-summary-put-mark-as-dormant ()
  "Mark the current article as dormant without moving."
  (interactive)
  (nnus-summary--put-mark "dormant" 'stay))

(defun nnus-summary-put-mark-as-dormant-next ()
  "Mark the current article as dormant and move to the next article."
  (interactive)
  (nnus-summary--put-mark "dormant" 'next))

(defun nnus-summary-put-mark-as-dormant-next-unread ()
  "Mark the current article as dormant and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "dormant" 'next-unread))

(defun nnus-summary-put-mark-as-dormant-prev ()
  "Mark the current article as dormant and move to the previous row."
  (interactive)
  (nnus-summary--put-mark "dormant" 'prev))

(defun nnus-summary-put-mark-as-dormant-prev-unread ()
  "Mark the current article as dormant and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "dormant" 'prev-unread))

(defun nnus-summary-put-mark-as-expirable ()
  "Mark the current article as expirable without moving."
  (interactive)
  (nnus-summary--put-mark "expirable" 'stay))

(defun nnus-summary-put-mark-as-expirable-next ()
  "Mark the current article as expirable and move to the next row."
  (interactive)
  (nnus-summary--put-mark "expirable" 'next))

(defun nnus-summary-put-mark-as-expirable-next-unread ()
  "Mark the current article as expirable and move to next unread."
  (interactive)
  (nnus-summary--put-mark "expirable" 'next-unread))

(defun nnus-summary-put-mark-as-expirable-prev ()
  "Mark the current article as expirable and move to previous row."
  (interactive)
  (nnus-summary--put-mark "expirable" 'prev))

(defun nnus-summary-put-mark-as-expirable-prev-unread ()
  "Mark the current article as expirable and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "expirable" 'prev-unread))

;;;; Process/Prefix (`#`, `M P *`, `T #`, `M-&`, `&`)

(defun nnus-summary--process-rpc
    (op &optional targets pattern field unmark backward)
  "Call `view.process' for OP and optional TARGETS/PATTERN/FIELD.
UNMARK and BACKWARD control regexp unmarking and reverse match order.
Returns the daemon response plist."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary--view :op op)))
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
      (setq nnus-summary--process-count cnt)
      (nnus-summary--repaint-footer-in-place)
      res)))

(defun nnus-summary-mark-as-processable (&optional n unmark)
  "Set the `#` process mark on the next N articles (or active region).
When N is negative, mark backward.  When UNMARK is non-nil, clear the
process mark instead."
  (interactive "P")
  (if (and (null n) (use-region-p))
      (if unmark
          (nnus-summary-unmark-region (region-beginning) (region-end))
        (nnus-summary-mark-region (region-beginning) (region-end)))
    (let ((aid (nnus-summary--aid-at-point))
          (count (prefix-numeric-value n)))
      (unless aid
        (user-error "No article on current line"))
      (when (/= count 0)
        (let* ((op (cond
                    (unmark "clear")
                    (nnus-process-mark-toggle "toggle")
                    (t "set")))
               (res (nnus-summary--process-rpc
                     op (list :n count :current aid)))
               (resolved (or (plist-get res :resolved) [])))
          (nnus-summary--apply-local-mflags
           resolved
           (lambda (mf)
             (pcase op
               ("clear"
                (logand mf (lognot nnus-summary--mflag-processable)))
               ("toggle"
                (logxor mf nnus-summary--mflag-processable))
               (_
                (logior mf nnus-summary--mflag-processable)))))
          (nnus-summary-next-line count))))))

(defun nnus-summary-unmark-as-processable (&optional n)
  "Remove the `#` process mark from the next N articles (or region)."
  (interactive "P")
  (nnus-summary-mark-as-processable n t))

(defun nnus-summary-unmark-all-processable ()
  "Remove all `#` process marks in the current Summary buffer."
  (interactive)
  (let* ((res (nnus-summary--process-rpc "none"))
         (prev (or (plist-get res :resolved) [])))
    (nnus-summary--apply-local-mflags
     'all
     (lambda (mf)
       (logand mf (lognot nnus-summary--mflag-processable))))
    (message "Unmarked %d process-marked article%s"
             (length prev) (if (= (length prev) 1) "" "s"))))

(defun nnus-summary-invert-processable ()
  "Invert `#` process marks across all articles in this Summary view."
  (interactive)
  (let ((res (nnus-summary--process-rpc "invert")))
    (nnus-summary--refresh-visible-from-daemon)
    (message "%d article%s process-marked"
             (or (plist-get res :count) 0)
             (if (eql (plist-get res :count) 1) "" "s"))))

(defun nnus-summary-save-process-mark ()
  "Push the current set of `#` process-marked articles onto the stack."
  (interactive)
  (let ((res (nnus-summary--process-rpc "push")))
    (message "Saved %d process mark%s (stack depth %d)"
             (or (plist-get res :count) 0)
             (if (eql (plist-get res :count) 1) "" "s")
             (or (plist-get res :stack_depth) 0))))

(defun nnus-summary-yank-process-mark ()
  "Pop the top saved `#` process mark set from the stack."
  (interactive)
  (let ((res (nnus-summary--process-rpc "pop")))
    (nnus-summary--refresh-visible-from-daemon)
    (message "Restored %d process mark%s (stack depth %d)"
             (or (plist-get res :count) 0)
             (if (eql (plist-get res :count) 1) "" "s")
             (or (plist-get res :stack_depth) 0))))

(defun nnus-summary-kill-process-mark ()
  "Push the current `#` process mark set onto the stack and clear it."
  (interactive)
  (let ((res (nnus-summary--process-rpc "kill")))
    (nnus-summary--apply-local-mflags
     'all
     (lambda (mf)
       (logand mf (lognot nnus-summary--mflag-processable))))
    (message "Killed process marks (stack depth %d)"
             (or (plist-get res :stack_depth) 0))))

(defun nnus-summary-mark-buffer ()
  "Set the `#` process mark on every article in this Summary view."
  (interactive)
  (let ((res (nnus-summary--process-rpc "all")))
    (nnus-summary--apply-local-mflags
     'all
     (lambda (mf) (logior mf nnus-summary--mflag-processable)))
    (message "Marked %d articles" (or (plist-get res :count) 0))))

(defun nnus-summary-mark-all-series ()
  "Set the `#` process mark on all articles in series order."
  (interactive)
  (let ((res (nnus-summary--process-rpc "series-all")))
    (nnus-summary--refresh-visible-from-daemon)
    (message "Marked %d articles in series order"
             (or (plist-get res :count) 0))))

(defun nnus-summary-mark-series ()
  "Set the `#` process mark on all articles in the current series."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary--process-rpc
                 "series" (list :current aid)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary--apply-local-mflags
       resolved
       (lambda (mf) (logior mf nnus-summary--mflag-processable)))
      (message "Marked %d article%s in series"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-mark-sparse-series ()
  "Complete `#` process marks for every series with a marked article."
  (interactive)
  (let* ((res (nnus-summary--process-rpc "sparse"))
         (resolved (or (plist-get res :resolved) [])))
    (nnus-summary--refresh-visible-from-daemon)
    (message "Marked %d article%s across sparse series"
             (length resolved)
             (if (= (length resolved) 1) "" "s"))))

(defun nnus-summary-mark-thread ()
  "Set the `#` process mark on all articles downwards in this thread."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary--process-rpc
                 "thread-set" (list :current aid)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary--apply-local-mflags
       resolved
       (lambda (mf) (logior mf nnus-summary--mflag-processable)))
      (message "Marked %d article%s in subthread"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-unmark-thread ()
  "Clear the `#` process mark on all articles downwards in thread."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary--process-rpc
                 "thread-clear" (list :current aid)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary--apply-local-mflags
       resolved
       (lambda (mf)
         (logand mf (lognot nnus-summary--mflag-processable))))
      (message "Unmarked %d article%s in subthread"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-mark-region (beg end)
  "Set the `#` process mark on all articles between BEG and END."
  (interactive "r")
  (let ((reg (nnus-summary--region-aids beg end)))
    (unless reg
      (user-error "No articles in region"))
    (let* ((res (nnus-summary--process-rpc
                 "set" (list :region reg)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary--apply-local-mflags
       resolved
       (lambda (mf) (logior mf nnus-summary--mflag-processable)))
      (deactivate-mark)
      (message "Marked %d article%s in region"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-unmark-region (beg end)
  "Remove the `#` process mark from all articles between BEG and END."
  (interactive "r")
  (let ((reg (nnus-summary--region-aids beg end)))
    (unless reg
      (user-error "No articles in region"))
    (let* ((res (nnus-summary--process-rpc
                 "clear" (list :region reg)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary--apply-local-mflags
       resolved
       (lambda (mf)
         (logand mf (lognot nnus-summary--mflag-processable))))
      (deactivate-mark)
      (message "Unmarked %d article%s in region"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-mark-by-regexp (regexp &optional unmark)
  "Set `#` process mark on articles whose subjects match REGEXP.
When UNMARK is non-nil, remove the process mark instead."
  (interactive "sMark (regexp): \nP")
  (let* ((res (nnus-summary--process-rpc
               "regexp" nil regexp "subject" (and unmark t)))
         (resolved (or (plist-get res :resolved) [])))
    (nnus-summary--apply-local-mflags
     resolved
     (lambda (mf)
       (if unmark
           (logand mf (lognot nnus-summary--mflag-processable))
         (logior mf nnus-summary--mflag-processable))))
    (message "%s %d article%s matching %s"
             (if unmark "Unmarked" "Marked")
             (length resolved)
             (if (= (length resolved) 1) "" "s")
             regexp)))

(defun nnus-summary-unmark-by-regexp (regexp)
  "Remove `#` process mark from articles matching REGEXP."
  (interactive "sUnmark (regexp): ")
  (nnus-summary-mark-by-regexp regexp t))

(defvar nnus-summary--batch-mark-commands
  '((nnus-summary-mark-as-read-forward . "read")
    (nnus-summary-mark-as-read-backward . "read")
    (nnus-summary-put-mark-as-read . "read")
    (nnus-summary-put-mark-as-read-next . "read")
    (nnus-summary-put-mark-as-read-next-unread . "read")
    (nnus-summary-put-mark-as-read-prev . "read")
    (nnus-summary-put-mark-as-read-prev-unread . "read")
    (nnus-summary-clear-mark-forward . "clear")
    (nnus-summary-clear-mark-backward . "clear")
    (nnus-summary-put-mark-as-unread . "clear")
    (nnus-summary-put-mark-as-unread-next . "clear")
    (nnus-summary-put-mark-as-unread-next-unread . "clear")
    (nnus-summary-put-mark-as-unread-prev . "clear")
    (nnus-summary-put-mark-as-unread-prev-unread . "clear")
    (nnus-summary-tick-article-forward . "tick")
    (nnus-summary-tick-article-backward . "tick")
    (nnus-summary-put-mark-as-ticked . "tick")
    (nnus-summary-put-mark-as-ticked-next . "tick")
    (nnus-summary-put-mark-as-ticked-next-unread . "tick")
    (nnus-summary-put-mark-as-ticked-prev . "tick")
    (nnus-summary-put-mark-as-ticked-prev-unread . "tick")
    (nnus-summary-mark-as-dormant . "dormant")
    (nnus-summary-put-mark-as-dormant . "dormant")
    (nnus-summary-put-mark-as-dormant-next . "dormant")
    (nnus-summary-put-mark-as-dormant-next-unread . "dormant")
    (nnus-summary-put-mark-as-dormant-prev . "dormant")
    (nnus-summary-put-mark-as-dormant-prev-unread . "dormant")
    (nnus-summary-mark-as-expirable . "expirable")
    (nnus-summary-put-mark-as-expirable . "expirable")
    (nnus-summary-put-mark-as-expirable-next . "expirable")
    (nnus-summary-put-mark-as-expirable-next-unread . "expirable")
    (nnus-summary-put-mark-as-expirable-prev . "expirable")
    (nnus-summary-put-mark-as-expirable-prev-unread . "expirable"))
  "Alist mapping Summary mark commands to batched `marks.apply' ops.")

(defun nnus-summary--work-targets (arg)
  "Build `TargetsWire' plist for ARG following Gnus Process/Prefix."
  (let ((aid (nnus-summary--aid-at-point)))
    (cond
     (arg
      (unless aid
        (user-error "No article on current line"))
      (list :n (prefix-numeric-value arg) :current aid))
     ((use-region-p)
      (let ((reg (nnus-summary--region-aids
                  (region-beginning) (region-end))))
        (unless reg
          (user-error "No articles in region"))
        (list :region reg)))
     (t
      (let ((t-pl (list :process t)))
        (when aid
          (setq t-pl (plist-put t-pl :current aid)))
        t-pl)))))

(defun nnus-summary--run-command-on-aids (cmd aids)
  "Execute Summary command CMD across AIDS vector or list."
  (let ((saved-aid nnus-summary--anchor-aid)
        (saved-idx nnus-summary--anchor-index))
    (unwind-protect
        (seq-doseq (aid aids)
          (unless (nnus-summary--goto-aid-in-buffer aid)
            (let* ((page-h (nnus-summary--page-height))
                   (slice (nnus-summary--fetch-and-cache
                           :anchor aid
                           :before page-h
                           :after (* 2 page-h)))
                   (idx (plist-get slice :index)))
              (nnus-summary--apply-slice-viewport
               slice (max 0 (- idx (/ page-h 3))) page-h idx)))
          (let ((current-prefix-arg nil))
            (call-interactively cmd)))
      (when saved-aid
        (unless (nnus-summary--goto-aid-in-buffer saved-aid)
          (nnus-summary--show-index saved-idx))))))

(defun nnus-summary-universal-argument (&optional arg)
  "Execute a Summary command on all Process/Prefix target articles.
Precedence matches Gnus: numeric ARG > active region > `#` process
marks (pushed and cleared) > current article."
  (interactive "P")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary--work-targets arg))
         (keys (read-key-sequence-vector "M-& "))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (if-let* ((mark-op (cdr (assq cmd
                                  nnus-summary--batch-mark-commands))))
        (let* ((res (nnus-summary--apply-marks-rpc mark-op targets))
               (cnt (length (or (plist-get res :resolved) []))))
          (when (use-region-p)
            (deactivate-mark))
          (message "Applied %s to %d article%s"
                   mark-op cnt (if (= cnt 1) "" "s")))
      (let* ((res (nnus-summary--process-rpc "list" targets))
             (aids (or (plist-get res :resolved) [])))
        (when (and (plist-get targets :process)
                   (> nnus-summary--process-count 0))
          (nnus-summary--process-rpc "kill")
          (nnus-summary--apply-local-mflags
           'all
           (lambda (mf)
             (logand mf (lognot nnus-summary--mflag-processable)))))
        (when (use-region-p)
          (deactivate-mark))
        (nnus-summary--run-command-on-aids cmd aids)))))

(defun nnus-summary-execute-command
    (header regexp keys &optional backward)
  "Find articles whose HEADER matches REGEXP and run command KEYS.
With prefix argument BACKWARD, iterate matches in reverse order."
  (interactive
   (list
    (let ((completion-ignore-case t))
      (completing-read
       "Header name: "
       '("Subject" "From" "Date" "Lines" "Number" "Message-ID" "Any")
       nil t nil nil "Subject"))
    (read-string "Regexp: ")
    (read-key-sequence-vector "Command: ")
    current-prefix-arg))
  (let* ((cmd (keymap-lookup nil (key-description keys) t))
         (field (pcase (downcase header)
                  ("from" "author")
                  ("date" "date")
                  ("lines" "lines")
                  ("number" "artnum")
                  ("message-id" "mid")
                  ("any" "any")
                  (_ "subject"))))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (let* ((res (nnus-summary--process-rpc
                 "match" nil regexp field nil (and backward t)))
           (aids (or (plist-get res :resolved) [])))
      (if (= (length aids) 0)
          (message "No articles matching %s: %s" header regexp)
        (if-let* ((mark-op (cdr (assq cmd
                                      nnus-summary--batch-mark-commands))))
            (let* ((mres (nnus-summary--apply-marks-rpc
                          mark-op (list :aids aids)))
                   (cnt (length (or (plist-get mres :resolved) []))))
              (message "Applied %s to %d matching article%s"
                       mark-op cnt (if (= cnt 1) "" "s")))
          (nnus-summary--run-command-on-aids cmd aids)
          (message "Executed %s on %d matching article%s"
                   (key-description keys) (length aids)
                   (if (= (length aids) 1) "" "s")))))))

;;;; Catch-up commands (`c`, `Z c`, `Z C`, `Z n`, `Z p`, `M C`, `M h`)

(defun nnus-summary-catchup (&optional all quietly)
  "Mark unread articles in the current Summary view as read.
With prefix argument ALL, also mark ticked and dormant articles as
read.  When QUIETLY is non-nil or `nnus-interactive-catchup' is nil,
skip confirmation.  Returns the count of marked articles, or nil."
  (interactive "P")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (when (or quietly
            (not nnus-interactive-catchup)
            (y-or-n-p
             (if all
                 "Mark absolutely all articles as read? "
               "Mark all unread articles as read? ")))
    (let* ((scope (if all "all" "unread-only"))
           (res (nnus-summary--apply-marks-rpc "read" nil scope))
           (cnt (length (or (plist-get res :resolved) []))))
      (message "Marked %d article%s as read"
               cnt (if (= cnt 1) "" "s"))
      cnt)))

(defun nnus-summary-catchup-all (&optional quietly)
  "Mark all articles in the current Summary view as read.
When QUIETLY is non-nil, skip confirmation."
  (interactive "P")
  (nnus-summary-catchup t quietly))

(defun nnus-summary-catchup-from-here (&optional all)
  "Mark unread articles from point (inclusive) to end as read.
With prefix argument ALL, also mark ticked and dormant articles."
  (interactive "P")
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary--apply-marks-rpc
                 "read" (list :current aid) "from-here" (and all t)))
           (cnt (length (or (plist-get res :resolved) []))))
      (message "Marked %d article%s as read from here"
               cnt (if (= cnt 1) "" "s")))))

(defun nnus-summary-catchup-to-here (&optional all)
  "Mark unread articles before point as read.
With prefix argument ALL, also mark ticked and dormant articles."
  (interactive "P")
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary--apply-marks-rpc
                 "read" (list :current aid) "to-here" (and all t)))
           (cnt (length (or (plist-get res :resolved) []))))
      (message "Marked %d article%s as read up to here"
               cnt (if (= cnt 1) "" "s")))))

(defun nnus-summary-catchup-and-exit (&optional all quietly)
  "Mark unread articles in this group as read, then exit Summary.
With prefix argument ALL, mark ticked and dormant articles too.
When QUIETLY is non-nil, skip confirmation."
  (interactive "P")
  (when (nnus-summary-catchup all quietly)
    (nnus-summary-exit)))

(defun nnus-summary-catchup-all-and-exit (&optional quietly)
  "Mark all articles in this group as read, then exit Summary.
When QUIETLY is non-nil, skip confirmation."
  (interactive "P")
  (nnus-summary-catchup-and-exit t quietly))

(defun nnus-summary-catchup-and-goto-next-group (&optional all)
  "Catch up the current group and open the next unread group.
With prefix argument ALL, mark ticked and dormant articles too."
  (interactive "P")
  (when (nnus-summary-catchup all)
    (nnus-summary-next-group)))

(defun nnus-summary-catchup-and-goto-prev-group (&optional all)
  "Catch up the current group and open the previous unread group.
With prefix argument ALL, mark ticked and dormant articles too."
  (interactive "P")
  (when (nnus-summary-catchup all)
    (nnus-summary-prev-group)))

;;;; Insert ticked / dormant articles into current view (`Y t`, `Y d`)

(defun nnus-summary--reopen-with-extra (ticked dormant label)
  "Reopen current view enabling TICKED and/or DORMANT inclusion.
LABEL is used in the echo-area feedback message."
  (unless nnus-summary--gid
    (user-error "No active summary group"))
  (let ((prev-total nnus-summary--total)
        (anchor nnus-summary--anchor-aid)
        (screen-row (max 0 (- nnus-summary--anchor-index
                              nnus-summary--start-index)))
        (gid nnus-summary--gid)
        (all nnus-summary--all)
        (last nnus-summary--last)
        (eph nnus-summary--ephemeral)
        (mode nnus-summary--mode)
        (sort nnus-summary--sort)
        (ret nnus-summary--return-to)
        (inc-t (or ticked nnus-summary--include-ticked))
        (inc-d (or dormant nnus-summary--include-dormant)))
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
         (let ((added (max 0 (- nnus-summary--total prev-total))))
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

;;;; Article saving, piping, and MIME commands (`O *`, `X m`, `K b/m`)

(defun nnus-summary--resolve-work-aids (&optional arg)
  "Resolve Process/Prefix target `aid' vector for prefix ARG.
Follows classic precedence: numeric ARG > active region > `#` process
marks (pushed and cleared) > current article."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary--work-targets arg))
         (res (nnus-summary--process-rpc "list" targets))
         (aids (or (plist-get res :resolved) [])))
    (when (= (length aids) 0)
      (user-error "No articles selected"))
    (when (and (plist-get targets :process)
               (> nnus-summary--process-count 0))
      (nnus-summary--process-rpc "kill")
      (nnus-summary--apply-local-mflags
       'all
       (lambda (mf)
         (logand mf (lognot nnus-summary--mflag-processable)))))
    (when (use-region-p)
      (deactivate-mark))
    aids))

(defun nnus-summary--default-save-file (format)
  "Compute a default filename for saving in FORMAT."
  (require 'nnus-article)
  (let* ((dir (or nnus-article-save-directory default-directory))
         (base (if (and (stringp nnus-summary--group-name)
                        (not (string-empty-p nnus-summary--group-name)))
                   nnus-summary--group-name
                 "nnus-saved"))
         (name (pcase format
                 ("mbox" (concat base ".mbox"))
                 ("body" (concat base ".txt"))
                 (_ base))))
    (expand-file-name name dir)))

(defun nnus-summary--aids-all-fetched-p (aids)
  "Return non-nil when every article in AIDS is known fetched locally."
  (and (> (length aids) 0)
       (cl-every
        (lambda (aid)
          (let ((found nil))
            (seq-doseq (row nnus-summary--rows)
              (when (eql (nnus-summary--row-aid row) aid)
                (setq found
                      (/= (logand (nnus-summary--row-mflags row)
                                  nnus-summary--mflag-fetched)
                          0))))
            found))
        aids)))

(defun nnus-summary--save-articles-async
    (buf aids idx format append final total-bytes first)
  "Asynchronously save AIDS from IDX into FINAL using FORMAT in BUF.
APPEND, TOTAL-BYTES, and FIRST track batch append and byte totals."
  (if (>= idx (length aids))
      (message "Saved %d article%s to %s (%d bytes)"
               (length aids) (if (= (length aids) 1) "" "s")
               final total-bytes)
    (let* ((aid (aref aids idx))
           (eff-append (or append (not first)))
           (view (and (buffer-live-p buf)
                      (buffer-local-value 'nnus-summary--view buf)))
           (gid (and (buffer-live-p buf)
                     (buffer-local-value 'nnus-summary--gid buf)))
           (params (list :aid aid
                         :op "save"
                         :format format
                         :dest final
                         :append (if eff-append t :false)
                         :mark_saved t
                         :fetch t)))
      (when view
        (setq params (plist-put params :view view)))
      (when gid
        (setq params (plist-put params :group gid)))
      (nnus-ipc-call-async
       "article.part" params
       (lambda (res _blob)
         (when (buffer-live-p buf)
           (nnus-article--sync-saved-mark buf aid res))
         (nnus-summary--save-articles-async
          buf aids (1+ idx) format append final
          (+ total-bytes (or (plist-get res :bytes) 0))
          nil))
       (lambda (err)
         (message "nnus: save failed for article %d: %s"
                  aid (or (plist-get err :msg)
                          (plist-get err :code)
                          "error")))))))

(defun nnus-summary--save-articles-with-format
    (format append &optional arg filename)
  "Save Process/Prefix articles for ARG in FORMAT to FILENAME.
When APPEND is non-nil, append to FILENAME; when nil, overwrite on the
first article and append subsequent articles in the batch."
  (require 'nnus-article)
  (let* ((aids (nnus-summary--resolve-work-aids arg))
         (def-file (nnus-summary--default-save-file format))
         (def-dir (file-name-directory def-file))
         (def-name (file-name-nondirectory def-file))
         (dest
          (expand-file-name
           (or filename
               (read-file-name
                (format "%s %d article%s (%s) to: "
                        (if append "Append" "Write")
                        (length aids)
                        (if (= (length aids) 1) "" "s")
                        format)
                def-dir def-file nil def-name))))
         (final (if (file-directory-p dest)
                    (expand-file-name def-name dest)
                  dest))
         (do-async
          (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                         (nnus-ipc-should-wait-p t nil)))
               (not (nnus-summary--aids-all-fetched-p aids)))))
    (if do-async
        (progn
          (message "Saving %d article%s to %s in background..."
                   (length aids) (if (= (length aids) 1) "" "s")
                   final)
          (nnus-summary--save-articles-async
           (current-buffer) aids 0 format append final 0 t)
          final)
      (let ((total-bytes 0)
            (first t))
        (seq-doseq (aid aids)
          (let* ((eff-append (or append (not first)))
                 (params (list :aid aid
                               :op "save"
                               :format format
                               :dest final
                               :append (if eff-append t :false)
                               :mark_saved t
                               :fetch t)))
            (when nnus-summary--view
              (setq params (plist-put params :view nnus-summary--view)))
            (when nnus-summary--gid
              (setq params (plist-put params :group nnus-summary--gid)))
            (let* ((reply (nnus-ipc-call "article.part" params))
                   (res (car reply)))
              (setq total-bytes (+ total-bytes
                                   (or (plist-get res :bytes) 0))
                    first nil)
              (nnus-article--sync-saved-mark
               (current-buffer) aid res))))
        (message "Saved %d article%s to %s (%d bytes)"
                 (length aids) (if (= (length aids) 1) "" "s")
                 final total-bytes)
        final))))

;;;###autoload
(defun nnus-summary-save-article (&optional arg filename)
  "Save Process/Prefix articles for ARG using `nnus-default-article-saver'.
Optional FILENAME skips the interactive file prompt."
  (interactive "P")
  (if filename
      (funcall nnus-default-article-saver arg filename)
    (funcall nnus-default-article-saver arg)))

;;;###autoload
(defun nnus-summary-save-article-mail (&optional arg filename)
  "Append Process/Prefix articles for ARG in Unix mbox format to FILENAME."
  (interactive "P")
  (nnus-summary--save-articles-with-format "mbox" t arg filename))

;;;###autoload
(defun nnus-summary-save-article-file (&optional arg filename)
  "Append Process/Prefix articles for ARG as raw RFC 5322 to FILENAME."
  (interactive "P")
  (nnus-summary--save-articles-with-format "raw" t arg filename))

;;;###autoload
(defun nnus-summary-write-article-file (&optional arg filename)
  "Write Process/Prefix articles for ARG as raw RFC 5322 to FILENAME.
Overwrites FILENAME when it already exists."
  (interactive "P")
  (nnus-summary--save-articles-with-format "raw" nil arg filename))

;;;###autoload
(defun nnus-summary-save-article-body-file (&optional arg filename)
  "Append Process/Prefix article bodies for ARG to FILENAME."
  (interactive "P")
  (nnus-summary--save-articles-with-format "body" t arg filename))

;;;###autoload
(defun nnus-summary-write-article-body-file (&optional arg filename)
  "Write Process/Prefix article bodies for ARG to FILENAME.
Overwrites FILENAME when it already exists."
  (interactive "P")
  (nnus-summary--save-articles-with-format "body" nil arg filename))

(defun nnus-summary--pipe-articles-async (aids idx fmt cmd chunks)
  "Fetch AIDS asynchronously from IDX in FMT and pipe CHUNKS to CMD."
  (if (>= idx (length aids))
      (let ((payload (apply #'concat (nreverse chunks))))
        (nnus-article--pipe-bytes-to-command payload cmd))
    (let ((aid (aref aids idx)))
      (nnus-ipc-call-async
       "article.part"
       (list :aid aid :op "pipe" :format fmt :fetch t)
       (lambda (res blob)
         (let ((got (nnus-article--reply-bytes (cons res blob))))
           (if (eq (car got) 'notice)
               (message "%s" (cdr got))
             (nnus-summary--pipe-articles-async
              aids (1+ idx) fmt cmd (cons (cdr got) chunks)))))
       (lambda (err)
         (message "nnus: pipe fetch failed for article %d: %s"
                  aid (or (plist-get err :msg)
                          (plist-get err :code)
                          "error")))))))

;;;###autoload
(defun nnus-summary-pipe-output (&optional arg command)
  "Pipe Process/Prefix articles for ARG into shell COMMAND (`|', `O p').
Honors `nnus-summary-pipe-output-default-command' and symbolic prefix
`r' (raw full RFC 5322 headers)."
  (interactive "P")
  (require 'nnus-article)
  (let* ((aids (nnus-summary--resolve-work-aids arg))
         (cmd (or command
                  nnus-summary-pipe-output-default-command
                  (read-shell-command
                   (format "Pipe %d article%s to command: "
                           (length aids)
                           (if (= (length aids) 1) "" "s")))))
         (fmt (if (memq nnus-summary--symbolic-arg '(?b b))
                  "body"
                "raw"))
         (do-async
          (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                         (nnus-ipc-should-wait-p t nil)))
               (not (nnus-summary--aids-all-fetched-p aids)))))
    (when (string-empty-p (string-trim cmd))
      (user-error "Shell command must not be empty"))
    (if do-async
        (progn
          (message "Fetching %d article%s for pipe in background..."
                   (length aids) (if (= (length aids) 1) "" "s"))
          (nnus-summary--pipe-articles-async aids 0 fmt cmd nil)
          'pending)
      (let ((chunks nil))
        (seq-doseq (aid aids)
          (let* ((reply (nnus-ipc-call
                         "article.part"
                         (list :aid aid
                               :op "pipe"
                               :format fmt
                               :fetch t)))
                 (got (nnus-article--reply-bytes reply)))
            (when (eq (car got) 'notice)
              (user-error "%s" (cdr got)))
            (push (cdr got) chunks)))
        (let ((payload (apply #'concat (nreverse chunks))))
          (nnus-article--pipe-bytes-to-command payload cmd))))))

(defun nnus-summary--unique-part-path (dir name)
  "Return a non-colliding file path for NAME inside DIR."
  (let* ((cand (expand-file-name name dir))
         (stem (file-name-sans-extension name))
         (ext (file-name-extension name t))
         (n 2))
    (while (file-exists-p cand)
      (setq cand (expand-file-name
                  (format "%s-%d%s" stem n (or ext ""))
                  dir)
            n (1+ n)))
    cand))

(defun nnus-summary--save-parts-queue-async
    (buf aids idx rx reverse target-dir saved)
  "Asynchronously fetch AIDS from IDX in BUF and save matching parts.
RX, REVERSE, TARGET-DIR, and SAVED track MIME filter and output state."
  (if (>= idx (length aids))
      (message "Saved %d MIME part%s matching %s into %s"
               saved (if (= saved 1) "" "s") rx target-dir)
    (let ((aid (aref aids idx)))
      (nnus-ipc-call-async
       "article.get"
       (list :aid aid :headers "standard" :select :false :fetch t)
       (lambda (res _blob)
         (let ((parts (or (plist-get res :parts) []))
               (matches nil))
           (seq-doseq (part parts)
             (let* ((mime (or (plist-get part :mime) ""))
                    (pid (plist-get part :id))
                    (ok (if reverse
                            (not (string-match-p rx mime))
                          (string-match-p rx mime))))
               (when (and pid ok)
                 (push part matches))))
           (nnus-summary--save-matched-parts-async
            buf aid (nreverse matches) target-dir
            (lambda (n)
              (nnus-summary--save-parts-queue-async
               buf aids (1+ idx) rx reverse target-dir (+ saved n))))))
       (lambda (err)
         (message "nnus: part scan failed for article %d: %s"
                  aid (or (plist-get err :msg)
                          (plist-get err :code)
                          "error"))
         (nnus-summary--save-parts-queue-async
          buf aids (1+ idx) rx reverse target-dir saved))))))

(defun nnus-summary--save-matched-parts-async
    (buf aid parts target-dir on-done &optional count)
  "Asynchronously save PARTS of AID for BUF into TARGET-DIR.
Invokes ON-DONE with accumulated saved COUNT when finished."
  (let ((acc (or count 0)))
    (if (null parts)
        (funcall on-done acc)
      (let* ((part (car parts))
             (pid (plist-get part :id))
             (fname (nnus-article--default-part-filename aid part))
             (dest (nnus-summary--unique-part-path target-dir fname))
             (view (and (buffer-live-p buf)
                        (buffer-local-value 'nnus-summary--view buf)))
             (gid (and (buffer-live-p buf)
                       (buffer-local-value 'nnus-summary--gid buf)))
             (params (list :aid aid
                           :part pid
                           :op "save"
                           :format "part"
                           :dest dest
                           :append :false
                           :mark_saved t
                           :fetch t)))
        (when view
          (setq params (plist-put params :view view)))
        (when gid
          (setq params (plist-put params :group gid)))
        (nnus-ipc-call-async
         "article.part" params
         (lambda (sres _blob)
           (when (buffer-live-p buf)
             (nnus-article--sync-saved-mark buf aid sres))
           (nnus-summary--save-matched-parts-async
            buf aid (cdr parts) target-dir on-done (1+ acc)))
         (lambda (_err)
           (nnus-summary--save-matched-parts-async
            buf aid (cdr parts) target-dir on-done acc)))))))

;;;###autoload
(defun nnus-summary-save-parts (type dir &optional arg reverse)
  "Save MIME parts matching regexp TYPE to DIR for Process/Prefix ARG.
When REVERSE is non-nil, save parts whose MIME type does not match TYPE."
  (interactive
   (list (read-string "Save MIME parts matching regexp (default .*): "
                      nil nil ".*")
         (read-directory-name
          "Save parts into directory: "
          (progn
            (require 'nnus-article)
            (or nnus-article-save-directory default-directory)))
         current-prefix-arg))
  (require 'nnus-article)
  (let* ((rx (if (string-empty-p (string-trim (or type "")))
                 ".*"
               type))
         (target-dir (expand-file-name dir))
         (aids (nnus-summary--resolve-work-aids arg))
         (do-async
          (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                         (nnus-ipc-should-wait-p t nil)))
               (not (nnus-summary--aids-all-fetched-p aids)))))
    (unless (file-directory-p target-dir)
      (make-directory target-dir t))
    (if do-async
        (progn
          (message "Saving MIME parts matching %s in background..." rx)
          (nnus-summary--save-parts-queue-async
           (current-buffer) aids 0 rx reverse target-dir 0)
          'pending)
      (let ((saved 0))
        (seq-doseq (aid aids)
          (let* ((reply (nnus-ipc-call
                         "article.get"
                         (list :aid aid
                               :headers "standard"
                               :select :false
                               :fetch t)))
                 (parts (or (plist-get (car reply) :parts) [])))
            (seq-doseq (part parts)
              (let* ((mime (or (plist-get part :mime) ""))
                     (pid (plist-get part :id))
                     (matched (if reverse
                                  (not (string-match-p rx mime))
                                (string-match-p rx mime))))
                (when (and pid matched)
                  (let* ((fname (nnus-article--default-part-filename
                                 aid part))
                         (dest (nnus-summary--unique-part-path
                                target-dir fname))
                         (params (list :aid aid
                                       :part pid
                                       :op "save"
                                       :format "part"
                                       :dest dest
                                       :append :false
                                       :mark_saved t
                                       :fetch t)))
                    (when nnus-summary--view
                      (setq params (plist-put params :view
                                              nnus-summary--view)))
                    (when nnus-summary--gid
                      (setq params (plist-put params :group
                                              nnus-summary--gid)))
                    (let ((sreply (nnus-ipc-call
                                   "article.part" params)))
                      (nnus-article--sync-saved-mark
                       (current-buffer) aid (car sreply))
                      (setq saved (1+ saved)))))))))
        (message "Saved %d MIME part%s matching %s into %s"
                 saved (if (= saved 1) "" "s") rx target-dir)
        saved))))

;;;###autoload
(defun nnus-summary-display-buttonized (&optional show-all-parts)
  "Display `*nnus-article*' fully MIME-buttonized (`K b').
With prefix argument SHOW-ALL-PARTS, also expand all branches of
`multipart/alternative'."
  (interactive "P")
  (require 'nnus-article)
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (need-rpc (or (not same-p) (and show-all-parts t))))
    (with-current-buffer abuf
      (setq nnus-article--mime-buttons-all t)
      (when show-all-parts
        (setq nnus-article--wash
              (plist-put (copy-sequence nnus-article--wash)
                         :view_all_parts t))))
    (if need-rpc
        (nnus-article--redisplay-washed ctx t)
      (nnus-article--refresh-buffer abuf t))
    (message "Article MIME buttons: %s"
             (if show-all-parts "all parts" "enabled"))))

;;;###autoload
(defun nnus-summary-repair-multipart ()
  "Repair a broken multipart article missing `Content-Type' (`K m')."
  (interactive)
  (require 'nnus-article)
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setq nnus-article--wash
            (plist-put (copy-sequence nnus-article--wash)
                       :repair_multipart t)))
    (nnus-article--redisplay-washed ctx t)
    (message "Repaired broken multipart structure")))

;;;; Limiting commands (`/' prefix and `x')

(defun nnus-summary--age-cutoff-seconds (days)
  "Return Unix seconds for local midnight (DAYS - 1) days ago.
Days are counted from midnight to midnight where today counts as
day one, matching classic newsreader age limiting."
  (let* ((now (append '(0 0 0) (nthcdr 3 (decode-time))))
         (delta (make-decoded-time :day (- (1- days))))
         (cutoff (encode-time (decoded-time-add now delta))))
    (floor (float-time cutoff))))

(defun nnus-summary--current-author-address ()
  "Return the parsed email address of the current row's author, or nil."
  (when-let* ((row (nnus-summary--row-at-point))
              (from (aref row 6)))
    (when (and (stringp from) (not (string-empty-p from)))
      (cadr (mail-extract-address-components from)))))

(defun nnus-summary--read-marks (prompt)
  "Prompt with PROMPT for one or more Gnus summary mark characters."
  (let ((cands '(" " "!" "?" "R" "r" "O" "E" "K" "Q"
                 "A" "F" "S" "." "#" "*" "%")))
    (seq-doseq (row nnus-summary--rows)
      (let* ((mf (nnus-summary--row-mflags row))
             (ch (cond
                  ((/= (logand mf nnus-summary--mflag-sparse) 0) "Q")
                  ((/= (logand mf nnus-summary--mflag-ticked) 0) "!")
                  ((/= (logand mf nnus-summary--mflag-dormant) 0) "?")
                  ((/= (logand mf nnus-summary--mflag-expirable) 0) "E")
                  ((/= (logand mf nnus-summary--mflag-killed) 0) "K")
                  ((/= (logand mf nnus-summary--mflag-unread) 0) " ")
                  (t "R"))))
        (cl-pushnew ch cands :test #'equal)))
    (completing-read prompt cands nil nil)))

(defun nnus-summary--apply-limit-result (res)
  "Apply daemon `view.limit.*' response RES to `*nnus-summary*'."
  (let ((snap (plist-get res :snap))
        (total (or (plist-get res :total) 0))
        (unread (plist-get res :unread))
        (unseen (plist-get res :unseen))
        (depth (or (plist-get res :depth) 0))
        (label (or (plist-get res :label) ""))
        (pcount (plist-get res :process_count))
        (changed (eq (plist-get res :changed) t)))
    (setq nnus-summary--limit-depth depth
          nnus-summary--limit-label label)
    (when (integerp unread)
      (setq nnus-summary--unread unread))
    (when (integerp unseen)
      (setq nnus-summary--unseen unseen))
    (when (integerp pcount)
      (setq nnus-summary--process-count pcount))
    (when changed
      (setq nnus-summary--total total)
      (nnus-summary--adopt-snap snap nil))
    res))

(defun nnus-summary--async-view-op-p ()
  "Return non-nil when heavy view operations should run asynchronously."
  (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                 (nnus-ipc-should-wait-p t nil)))
       (> nnus-summary--total nnus-summary--async-view-threshold)))

(defun nnus-summary--report-limit-result (res)
  "Apply and announce `view.limit.push' result RES."
  (let ((unk (or (plist-get res :unknown) 0))
        (part (eq (plist-get res :partial) t))
        (unidx (or (plist-get res :unindexed) 0)))
    (nnus-summary--apply-limit-result res)
    (cond
     ((and (eq (plist-get res :changed) t) part (> unidx 0))
      (message "Limit: %d articles (partial: %d unindexed)"
               (or (plist-get res :total) 0) unidx))
     ((and (eq (plist-get res :changed) t) (> unk 0))
      (message "Limit: %d articles (%d unknown)"
               (or (plist-get res :total) 0) unk)))
    res))

(defun nnus-summary--limit-push (op &rest args)
  "Push limit OP with keyword ARGS via `view.limit.push'.
Returns the full daemon response plist (or nil when dispatched
asynchronously on large views)."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((buf (current-buffer))
         (vid nnus-summary--view)
         (params (append (list :view vid :op op) args)))
    (setq nnus-summary--view-op-seq (1+ nnus-summary--view-op-seq))
    (if (and (nnus-summary--async-view-op-p)
             (not (member op '("insert-old" "insert-new"))))
        (let ((seq nnus-summary--view-op-seq))
          (setq nnus-summary--status "filtering...")
          (nnus-summary--repaint-header-in-place)
          (nnus-ipc-call-async
           "view.limit.push" params
           (lambda (res _blob)
             (when (and (buffer-live-p buf)
                        (eql vid (buffer-local-value
                                  'nnus-summary--view buf))
                        (eql seq (buffer-local-value
                                  'nnus-summary--view-op-seq buf)))
               (with-current-buffer buf
                 (setq nnus-summary--status nil)
                 (nnus-summary--report-limit-result res))))
           (lambda (err)
             (when (and (buffer-live-p buf)
                        (eql vid (buffer-local-value
                                  'nnus-summary--view buf))
                        (eql seq (buffer-local-value
                                  'nnus-summary--view-op-seq buf)))
               (with-current-buffer buf
                 (setq nnus-summary--status nil)
                 (nnus-summary--repaint-header-in-place)
                 (message "nnus: %s"
                          (or (plist-get err :msg)
                              (plist-get err :code)
                              "Limit failed"))))))
          nil)
      (condition-case err
          (let ((res (car (nnus-ipc-call "view.limit.push" params))))
            (nnus-summary--report-limit-result res))
        (nnus-ipc-rpc-error
         (let* ((code (nth 1 err))
                (msg (or (nth 2 err) "Limit failed"))
                (data (nth 3 err))
                (unk (and (listp data) (plist-get data :unknown)))
                (unidx (and (listp data)
                            (plist-get data :unindexed))))
           (cond
            ((and (equal code "not_found")
                  (integerp unidx) (> unidx 0))
             (user-error "%s (%d unindexed)" msg unidx))
            ((and (equal code "not_found")
                  (integerp unk) (> unk 0))
             (user-error "%s (%d unknown)" msg unk))
            (t (user-error "%s" msg)))))))))

(defun nnus-summary--limit-regex-push (op pattern not-matching &rest extra)
  "Push regexp limit OP matching PATTERN with NOT-MATCHING and EXTRA.
Respects Emacs `case-fold-search' and ignores empty PATTERN."
  (when (and (stringp pattern) (not (equal "" pattern)))
    (let ((res (apply #'nnus-summary--limit-push
                      op
                      :pattern pattern
                      :exclude (if not-matching t :false)
                      :case_fold (if case-fold-search t :false)
                      extra)))
      (plist-get res :removed))))

;;;###autoload
(defun nnus-summary-limit-to-subject (subject &optional not-matching)
  "Limit `*nnus-summary*' to articles whose Subject matches SUBJECT.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude subject (regexp): "
            "Limit to subject (regexp): "))
         current-prefix-arg))
  (nnus-summary--limit-regex-push "subject" subject not-matching))

;;;###autoload
(defun nnus-summary-limit-to-author (from &optional not-matching)
  "Limit `*nnus-summary*' to articles whose From matches FROM.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (let ((default (nnus-summary--current-author-address)))
     (list (read-string
            (concat
             (if current-prefix-arg
                 "Exclude author (regexp"
               "Limit to author (regexp")
             (if default
                 (format ", default \"%s\"): " default)
               "): "))
            nil nil default)
           current-prefix-arg)))
  (nnus-summary--limit-regex-push "author" from not-matching))

;;;###autoload
(defun nnus-summary-limit-to-address (address &optional not-matching)
  "Limit `*nnus-summary*' to articles matching ADDRESS in From/To/Cc.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches.
Articles without stored `To'/`Cc' extra headers still match `From'
and are reported as unknown."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude address (regexp): "
            "Limit to address (regexp): "))
         current-prefix-arg))
  (nnus-summary--limit-regex-push "address" address not-matching))

;;;###autoload
(defun nnus-summary-limit-to-recipient
    (recipient &optional not-matching)
  "Limit `*nnus-summary*' to articles matching RECIPIENT in To or Cc.
Unlike `nnus-summary-limit-to-address', `From' is not matched.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude recipient (regexp): "
            "Limit to recipient (regexp): "))
         current-prefix-arg))
  (nnus-summary--limit-regex-push "recipient" recipient not-matching))

;;;###autoload
(defun nnus-summary-limit-to-extra (header regexp &optional not-matching)
  "Limit `*nnus-summary*' to articles matching extra HEADER by REGEXP.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (let* ((hdrs (or nnus-summary-extra-headers '("To" "Cc" "Keywords")))
          (hdr (completing-read
                (if current-prefix-arg
                    "Exclude extra header: "
                  "Limit extra header: ")
                hdrs nil nil nil nil (car hdrs)))
          (rx (read-string
               (format "%s header %s (regexp): "
                       (if current-prefix-arg "Exclude" "Limit to")
                       hdr))))
     (list hdr rx current-prefix-arg)))
  (nnus-summary--limit-regex-push
   "extra" regexp not-matching :header header))

;;;###autoload
(defun nnus-summary-limit-to-unread (&optional all)
  "Limit `*nnus-summary*' to articles that are not marked as read.
By default, keeps unread, ticked (`!'), and dormant (`?') articles.
With prefix argument ALL, keep strictly pure unread articles only."
  (interactive "P")
  (plist-get
   (nnus-summary--limit-push "unread" :strict (if all t :false))
   :removed))

;;;###autoload
(defun nnus-summary-limit-to-marks (marks &optional reverse)
  "Limit `*nnus-summary*' to articles marked with any char in MARKS.
MARKS is a string of mark characters such as \"!?\".  When REVERSE
\(prefix argument) is non-nil, exclude articles with those marks."
  (interactive
   (list (nnus-summary--read-marks "Marks: ")
         current-prefix-arg))
  (plist-get
   (nnus-summary--limit-push
    "marks"
    :marks (if (listp marks) (concat marks) (or marks ""))
    :exclude (if reverse t :false))
   :removed))

;;;###autoload
(defun nnus-summary-limit-exclude-marks (marks &optional _reverse)
  "Exclude articles in `*nnus-summary*' marked with any char in MARKS.
MARKS is a string of mark characters such as \"DK\"."
  (interactive
   (list (nnus-summary--read-marks "Marks: ")
         current-prefix-arg))
  (nnus-summary-limit-to-marks marks t))

;;;###autoload
(defun nnus-summary-limit-to-age (age &optional younger-p)
  "Limit `*nnus-summary*' to articles older than (or equal) AGE days.
Days are counted from local midnight to midnight, where today counts
as day one.  With prefix argument YOUNGER-P, limit to articles
strictly younger than AGE days."
  (interactive
   (let* ((younger current-prefix-arg)
          (days (read-number
                 (if younger
                     "Limit to articles younger than days: "
                   "Limit to articles older than days: "))))
     (list days younger)))
  (let ((cutoff (nnus-summary--age-cutoff-seconds age)))
    (plist-get
     (nnus-summary--limit-push
      "age"
      :days age
      :cutoff cutoff
      :younger (if younger-p t :false))
     :removed)))

;;;###autoload
(defun nnus-summary-limit-to-articles (n)
  "Limit `*nnus-summary*' to Process/Prefix target articles N.
With numeric prefix N, limit to the next (or previous) N articles.
Without a prefix, limit to the `#` process-marked articles (clearing
process marks), or the current article if none are marked."
  (interactive "P")
  (let* ((aid (nnus-summary--aid-at-point))
         (targets
          (cond
           ((integerp n)
            (list :n n :current aid))
           ((consp n)
            (list :n (prefix-numeric-value n) :current aid))
           ((use-region-p)
            (let ((reg (nnus-summary--region-aids
                        (region-beginning) (region-end))))
              (if reg
                  (list :region reg :current aid)
                (list :process t :current aid))))
           (t (list :process t :current aid)))))
    (plist-get
     (nnus-summary--limit-push "articles" :targets targets)
     :removed)))

;;;###autoload
(defun nnus-summary-limit-to-unseen ()
  "Limit `*nnus-summary*' to unseen articles."
  (interactive)
  (plist-get (nnus-summary--limit-push "unseen") :removed))

;;;###autoload
(defun nnus-summary-limit-to-replied (&optional unreplied)
  "Limit `*nnus-summary*' to replied articles.
With prefix argument UNREPLIED, limit to unreplied articles instead."
  (interactive "P")
  (plist-get
   (nnus-summary--limit-push
    "replied" :exclude (if unreplied t :false))
   :removed))

;;;###autoload
(defun nnus-summary-limit-to-singletons (&optional threadsp)
  "Limit `*nnus-summary*' to single-article threads.
With prefix argument THREADSP, limit to multi-article threads."
  (interactive "P")
  (let ((res (nnus-summary--limit-push
              "singletons" :exclude (if threadsp t :false))))
    (when (and res (not (eq (plist-get res :changed) t)))
      (message "No messages matched"))
    (plist-get res :removed)))

;;;###autoload
(defun nnus-summary-limit-exclude-dormant ()
  "Hide all dormant (`?') articles in `*nnus-summary*'."
  (interactive)
  (plist-get (nnus-summary--limit-push "exclude-dormant") :removed))

;;;###autoload
(defun nnus-summary-limit-include-dormant ()
  "Display hidden dormant (`?') articles from this view's base set."
  (interactive)
  (plist-get (nnus-summary--limit-push "include-dormant") :removed))

;;;###autoload
(defun nnus-summary-limit-exclude-childless-dormant ()
  "Hide dormant (`?') articles that have no visible children."
  (interactive)
  (plist-get
   (nnus-summary--limit-push "exclude-childless-dormant")
   :removed))

;;;###autoload
(defun nnus-summary-limit-include-thread (&optional thread-only)
  "Include hidden articles belonging to the current article's thread.
Also includes hidden articles in the view's base set sharing the
same simplified subject, pushing a single limit frame.  With prefix
argument THREAD-ONLY, restrict `*nnus-summary*' strictly to that
thread."
  (interactive "P")
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (plist-get
     (nnus-summary--limit-push
      "include-thread"
      :targets (list :current aid)
      :thread_only (if thread-only t :false))
     :removed)))

;;;###autoload
(defun nnus-summary-limit-to-display-predicate ()
  "Limit `*nnus-summary*' using the group's `display' parameter.
Honors buffer-local `nnus-summary-display-predicate' when non-nil;
otherwise evaluates `group_info.params.display' on `nnusd'."
  (interactive)
  (let ((args (when nnus-summary-display-predicate
                (list :predicate nnus-summary-display-predicate))))
    (plist-get
     (apply #'nnus-summary--limit-push "display-predicate" args)
     :removed)))

;;;###autoload
(defun nnus-summary-limit-mark-excluded-as-read (&optional all)
  "Mark all unread articles excluded by active limits as read (`/ C').
By default, skips excluded ticked (`!') and dormant (`?') articles.
With prefix argument ALL, mark excluded ticked and dormant articles
read as well."
  (interactive "P")
  (let* ((res (nnus-summary--apply-marks-rpc
               "read" nil "excluded" (and all t)))
         (n (length (or (plist-get res :resolved) []))))
    (message "Marked %d excluded article%s as read"
             n (if (= n 1) "" "s"))
    n))

;;;###autoload
(defun nnus-summary-insert-old-articles (&optional all)
  "Insert older or already-read articles from this group (`/ o').
With numeric prefix ALL, insert that many newest older articles.
With non-numeric prefix ALL (`C-u'), insert all older articles
without prompting.  Otherwise prompt when more than
`nnus-large-newsgroup' older articles are available."
  (interactive "P")
  (let* ((args
          (cond
           ((integerp all)
            (list :count (max 0 all) :all :false))
           (all
            (list :all t))
           ((integerp nnus-large-newsgroup)
            (list :all :false :max_auto nnus-large-newsgroup))
           (t (list :all t))))
         (res (apply #'nnus-summary--limit-push "insert-old" args)))
    (cond
     ((eq (plist-get res :prompt_needed) t)
      (let* ((avail (or (plist-get res :available) 0))
             (input (read-string
                     (format
                      "How many articles from %s (default %d): "
                      nnus-summary--group-name avail)
                     nil nil (number-to-string avail)))
             (num (if (string-match-p "^[ \t]*$" input)
                      avail
                    (string-to-number input))))
        (if (<= num 0)
            0
          (let ((r2 (nnus-summary--limit-push
                     "insert-old" :count num :all :false)))
            (plist-get r2 :removed)))))
     ((not (eq (plist-get res :changed) t))
      (message "No old news.")
      0)
     (t
      (plist-get res :removed)))))

;;;###autoload
(defun nnus-summary-insert-new-articles ()
  "Insert newly arrived articles into `*nnus-summary*' (`/ N').
Adopts locally synced new articles immediately; if none are queued
on a remote NNTP server, starts a non-blocking background sync."
  (interactive)
  (let* ((res (nnus-summary--limit-push "insert-new" :sync_remote t))
         (changed (eq (plist-get res :changed) t))
         (added (or (plist-get res :available) 0))
         (job (plist-get res :job)))
    (cond
     (changed
      (setq nnus-summary--snap-next nil
            nnus-summary--pending-new 0)
      (message "Inserted %d new article%s"
               added (if (= added 1) "" "s"))
      (plist-get res :removed))
     (job
      (setq nnus-summary--sync-job job
            nnus-summary--status (format "syncing #%d..." job))
      (nnus-summary--repaint-header-in-place)
      (message "Checking %s for new articles in background..."
               nnus-summary--group-name)
      0)
     (t
      (message "No gnus is bad news")
      0))))

;;;###autoload
(defun nnus-summary-limit-to-bodies (query &optional not-matching)
  "Limit `*nnus-summary*' to articles whose indexed bodies match QUERY.
Powered by the local Tantivy body-tier index without downloading
unfetched articles; reports unindexed body counts when partial.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude body (query): "
            "Limit to body (query): "))
         current-prefix-arg))
  (let ((trimmed (string-trim (or query ""))))
    (unless (string-empty-p trimmed)
      (plist-get
       (nnus-summary--limit-push
        "body"
        :pattern trimmed
        :exclude (if not-matching t :false))
       :removed))))

;;;###autoload
(defun nnus-summary-limit-to-headers (query &optional not-matching)
  "Limit `*nnus-summary*' to articles whose indexed headers match QUERY.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude headers (query): "
            "Limit to headers (query): "))
         current-prefix-arg))
  (let ((trimmed (string-trim (or query ""))))
    (unless (string-empty-p trimmed)
      (plist-get
       (nnus-summary--limit-push
        "headers"
        :pattern trimmed
        :exclude (if not-matching t :false))
       :removed))))

;;;###autoload
(defun nnus-summary-make-group-from-search (name)
  "Persist the active search view as a permanent search group NAME.
Signals `user-error' when the current Summary buffer is not a search
view."
  (interactive
   (progn
     (unless (and (stringp nnus-summary--search-query)
                  (not (string-empty-p nnus-summary--search-query)))
       (user-error "%s is not a search group" nnus-summary--group-name))
     (list (read-string "Search group name: "))))
  (unless (and (stringp nnus-summary--search-query)
               (not (string-empty-p nnus-summary--search-query)))
    (user-error "%s is not a search group" nnus-summary--group-name))
  (let ((trimmed (string-trim (or name ""))))
    (when (string-empty-p trimmed)
      (user-error "Search group name must not be empty"))
    (let* ((res (car (nnus-ipc-call
                      "search.save"
                      (list :name trimmed
                            :q nnus-summary--search-query
                            :scope (or nnus-summary--search-scope
                                       "all")))))
           (gid (plist-get res :gid)))
      (when (fboundp 'nnus-group--reload-from-daemon)
        (when-let* ((gbuf (get-buffer "*nnus-group*")))
          (when (buffer-live-p gbuf)
            (with-current-buffer gbuf
              (ignore-errors (nnus-group--reload-from-daemon))))))
      (message "Saved search group %s (gid %d)" trimmed gid)
      res)))

;;;###autoload
(defun nnus-warp-to-article ()
  "Jump from a search Summary hit to its origin group (`A W')."
  (interactive)
  (let* ((aid (nnus-summary--aid-at-point))
         (idx (nnus-summary--index-at-point))
         (rel (and idx (- idx nnus-summary--start-index)))
         (orig (and rel
                    (vectorp nnus-summary--origins)
                    (>= rel 0)
                    (< rel (length nnus-summary--origins))
                    (aref nnus-summary--origins rel))))
    (unless (and aid orig (vectorp orig) (>= (length orig) 3))
      (user-error "No origin group for current article"))
    (let ((origin-gid (aref orig 0))
          (origin-name (aref orig 1))
          (origin-num (aref orig 2)))
      (nnus-summary-open :group origin-gid
                         :all t
                         :anchor-aid aid
                         :return-to 'group)
      (message "Warped to %s (article %d)" origin-name origin-num))))

;;;###autoload
(defun nnus-summary-pop-limit (&optional total)
  "Restore the previous Summary limit (`/ w').
With prefix argument TOTAL (`C-u / w'), pop all active limits and
restore the view's base snapshot."
  (interactive "P")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (setq nnus-summary--view-op-seq (1+ nnus-summary--view-op-seq)
        nnus-summary--status nil)
  (condition-case err
      (let ((res (car (nnus-ipc-call
                       "view.limit.pop"
                       (list :view nnus-summary--view
                             :all (if total t :false))))))
        (nnus-summary--apply-limit-result res)
        (plist-get res :removed))
    (nnus-ipc-rpc-error
     (user-error "%s" (or (nth 2 err) "No limit to pop")))))

;;;; Threading fold, hide, navigation, kill, and rethread (`T *')

(defun nnus-summary--thread-rpc (op &rest args)
  "Send `view.thread' with OP and keyword ARGS for the active view."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let ((params (append (list :view nnus-summary--view :op op) args)))
    (car (nnus-ipc-call "view.thread" params))))

(defun nnus-summary--thread-rpc-async
    (op args keep-screen-row &optional on-done)
  "Dispatch `view.thread' for OP and ARGS asynchronously on large views.
Applies results with KEEP-SCREEN-ROW and optional ON-DONE callback
guarded by `nnus-summary--view-op-seq'."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((buf (current-buffer))
         (vid nnus-summary--view)
         (params (append (list :view vid :op op) args))
         (seq (setq nnus-summary--view-op-seq
                    (1+ nnus-summary--view-op-seq))))
    (setq nnus-summary--status "threading...")
    (nnus-summary--repaint-header-in-place)
    (nnus-ipc-call-async
     "view.thread" params
     (lambda (res _blob)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary--view buf))
                  (eql seq (buffer-local-value
                            'nnus-summary--view-op-seq buf)))
         (with-current-buffer buf
           (setq nnus-summary--status nil)
           (if on-done
               (funcall on-done res)
             (when (eq (plist-get res :changed) t)
               (nnus-summary--apply-thread-result
                res keep-screen-row))
             (nnus-summary--repaint-header-in-place)))))
     (lambda (err)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary--view buf))
                  (eql seq (buffer-local-value
                            'nnus-summary--view-op-seq buf)))
         (with-current-buffer buf
           (setq nnus-summary--status nil)
           (nnus-summary--repaint-header-in-place)
           (message "nnus: %s"
                    (or (plist-get err :msg)
                        (plist-get err :code)
                        "Thread operation failed"))))))
    nil))

(defun nnus-summary--apply-thread-result
    (res &optional keep-screen-row)
  "Apply daemon `view.thread' response RES to `*nnus-summary*'.
When KEEP-SCREEN-ROW is non-nil, keep the landing row's screen line."
  (let ((snap (plist-get res :snap))
        (total (or (plist-get res :total) 0))
        (unread (plist-get res :unread))
        (unseen (plist-get res :unseen))
        (mode-str (plist-get res :mode))
        (target-aid (plist-get res :aid))
        (target-idx (plist-get res :index))
        (changed (eq (plist-get res :changed) t)))
    (when (integerp unread)
      (setq nnus-summary--unread unread))
    (when (integerp unseen)
      (setq nnus-summary--unseen unseen))
    (when (stringp mode-str)
      (setq nnus-summary--mode
            (if (equal mode-str "flat") 'flat 'threaded)))
    (cond
     ((and changed (integerp snap) (not (eql snap nnus-summary--snap)))
      (setq nnus-summary--total total)
      (nnus-summary--adopt-snap
       snap keep-screen-row target-aid t))
     ((and (integerp target-idx) (> total 0))
      (unless (nnus-summary--goto-index-in-buffer target-idx)
        (nnus-summary--show-index
         target-idx (/ (nnus-summary--page-height) 3))))
     ((and target-aid (> total 0))
      (unless (nnus-summary--goto-aid-in-buffer target-aid)
        (nnus-summary--adopt-snap
         (or snap nnus-summary--snap) keep-screen-row target-aid t))))
    res))

;;;###autoload
(defun nnus-summary-hide-thread ()
  "Collapse the subthread rooted at the current article (`T h')."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let ((res (nnus-summary--thread-rpc "collapse" :aid aid)))
      (when (eq (plist-get res :changed) t)
        (nnus-summary--apply-thread-result res t)
        t))))

;;;###autoload
(defun nnus-summary-show-thread ()
  "Expand the collapsed subthread at the current article (`T s')."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let ((res (nnus-summary--thread-rpc "expand" :aid aid)))
      (when (eq (plist-get res :changed) t)
        (nnus-summary--apply-thread-result res t)
        t))))

;;;###autoload
(defun nnus-summary-hide-all-threads ()
  "Collapse all top-level threads that have children (`T H')."
  (interactive)
  (let* ((aid (nnus-summary--aid-at-point))
         (args (when aid (list :aid aid))))
    (if (nnus-summary--async-view-op-p)
        (nnus-summary--thread-rpc-async "collapse-all" args nil)
      (let ((res (apply #'nnus-summary--thread-rpc "collapse-all" args)))
        (when (eq (plist-get res :changed) t)
          (nnus-summary--apply-thread-result res nil))
        (eq (plist-get res :changed) t)))))

;;;###autoload
(defun nnus-summary-show-all-threads ()
  "Expand all collapsed threads in `*nnus-summary*' (`T S')."
  (interactive)
  (let* ((aid (nnus-summary--aid-at-point))
         (args (when aid (list :aid aid))))
    (if (nnus-summary--async-view-op-p)
        (nnus-summary--thread-rpc-async "expand-all" args t)
      (let ((res (apply #'nnus-summary--thread-rpc "expand-all" args)))
        (when (eq (plist-get res :changed) t)
          (nnus-summary--apply-thread-result res t))
        (eq (plist-get res :changed) t)))))

;;;###autoload
(defun nnus-summary-toggle-threads (&optional arg)
  "Toggle threaded display in `*nnus-summary*'.
If prefix argument ARG is a positive number, turn threading on; if
zero or negative, switch to flat display."
  (interactive "P")
  (let* ((aid (nnus-summary--aid-at-point))
         (params (when aid (list :aid aid))))
    (when arg
      (setq params
            (append params
                    (list :threaded
                          (if (> (prefix-numeric-value arg) 0)
                              t
                            :false)))))
    (if (nnus-summary--async-view-op-p)
        (nnus-summary--thread-rpc-async
         "toggle-threading" params nil
         (lambda (res)
           (let ((mode-str (plist-get res :mode)))
             (nnus-summary--apply-thread-result res nil)
             (message "Threading is now %s"
                      (if (equal mode-str "flat") "off" "on")))))
      (let* ((res (apply #'nnus-summary--thread-rpc
                         "toggle-threading" params))
             (mode-str (plist-get res :mode)))
        (nnus-summary--apply-thread-result res nil)
        (message "Threading is now %s"
                 (if (equal mode-str "flat") "off" "on"))
        (not (equal mode-str "flat"))))))

;;;###autoload
(defun nnus-summary-kill-thread (&optional unmark)
  "Mark all articles in the current subthread.
Without prefix UNMARK, mark the subthread killed (`K') and move to
the next unread article.  With positive prefix, clear marks to
unread; with zero prefix, mark expirable (`E') and advance to next
unread; with negative prefix, tick (`!') the subthread.  Honors
`nnus-thread-hide-killed'."
  (interactive "P")
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((num (when unmark (prefix-numeric-value unmark)))
           (mark-kind (cond
                       ((null num) "killed")
                       ((> num 0) "unread")
                       ((= num 0) "expirable")
                       (t "ticked")))
           (res (nnus-summary--thread-rpc
                 "kill"
                 :aid aid
                 :mark mark-kind
                 :hide_killed (if nnus-thread-hide-killed t :false)))
           (affected (or (plist-get res :affected) []))
           (snap (plist-get res :snap)))
      (if (and (integerp snap) (not (eql snap nnus-summary--snap)))
          (nnus-summary--apply-thread-result res t)
        (let ((op-str (pcase mark-kind
                        ("ticked" "tick")
                        (_ mark-kind))))
          (when (> (length affected) 0)
            (nnus-summary--apply-local-mflags
             affected
             (lambda (old)
               (nnus-summary--mflags-for-op old op-str)))))
        (nnus-summary--apply-thread-result res t)
        (nnus-summary--repaint-header-in-place))
      (length affected))))

;;;###autoload
(defun nnus-summary-rethread-current ()
  "Force threading on and rethread the current article's thread (`T t')."
  (interactive)
  (let ((aid (nnus-summary--aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let ((res (nnus-summary--thread-rpc "rethread" :aid aid)))
      (nnus-summary--apply-thread-result res nil)
      aid)))

;;;###autoload
(defun nnus-summary-next-thread (&optional n)
  "Move to the Nth next thread at the same or shallower level (`T n').
If N is negative, move backward instead.  Returns the unfulfilled
step count (0 when all steps succeeded)."
  (interactive "p")
  (let* ((count (or n 1))
         (op (if (< count 0) "prev" "next"))
         (aid (nnus-summary--aid-at-point))
         (args (list :n (abs count))))
    (when aid
      (setq args (append args (list :aid aid))))
    (let* ((res (apply #'nnus-summary--thread-rpc op args))
           (rem (or (plist-get res :remaining) 0)))
      (nnus-summary--apply-thread-result res nil)
      (when (> rem 0)
        (message "No more threads"))
      rem)))

;;;###autoload
(defun nnus-summary-prev-thread (&optional n)
  "Move to the Nth previous thread at the same or shallower level (`T p').
Returns the unfulfilled step count."
  (interactive "p")
  (nnus-summary-next-thread (- (or n 1))))

;;;###autoload
(defun nnus-summary-down-thread (&optional n)
  "Move down N child levels in the current thread (`T d').
If N is negative, move up parent levels instead.  Returns the
unfulfilled step count."
  (interactive "p")
  (let* ((count (or n 1))
         (op (if (< count 0) "up" "down"))
         (aid (nnus-summary--aid-at-point))
         (args (list :n (abs count))))
    (when aid
      (setq args (append args (list :aid aid))))
    (let* ((res (apply #'nnus-summary--thread-rpc op args))
           (rem (or (plist-get res :remaining) 0)))
      (nnus-summary--apply-thread-result res nil)
      (when (> rem 0)
        (message "Can't go further"))
      rem)))

;;;###autoload
(defun nnus-summary-up-thread (&optional n)
  "Move up N parent levels in the current thread (`T u').
If N is negative, move down child levels instead.  Returns the
unfulfilled step count."
  (interactive "p")
  (nnus-summary-down-thread (- (or n 1))))

;;;###autoload
(defun nnus-summary-top-thread ()
  "Move to the root (`depth 0') of the current thread (`T o')."
  (interactive)
  (let* ((aid (nnus-summary--aid-at-point))
         (args (when aid (list :aid aid)))
         (res (apply #'nnus-summary--thread-rpc "top" args)))
    (nnus-summary--apply-thread-result res nil)
    (plist-get res :aid)))

;;;; Summary sorting commands (`C-c C-s *')

(defun nnus-summary--apply-sort-result (by res)
  "Apply and announce `view.sort' response RES for criterion BY."
  (let ((snap (plist-get res :snap))
        (total (or (plist-get res :total) 0))
        (unread (plist-get res :unread))
        (unseen (plist-get res :unseen))
        (label (or (plist-get res :label) ""))
        (unk (or (plist-get res :unknown) 0)))
    (setq nnus-summary--sort-label label
          nnus-summary--total total)
    (when (integerp unread)
      (setq nnus-summary--unread unread))
    (when (integerp unseen)
      (setq nnus-summary--unseen unseen))
    (when (integerp snap)
      (nnus-summary--adopt-snap snap nil nil t))
    (cond
     ((equal by "original")
      (message "Sorted by original order"))
     ((> unk 0)
      (message "Sorted by %s (%d without header sorted last)"
               label unk))
     (t
      (message "Sorted by %s" label)))
    res))

(defun nnus-summary--sort-by (by &optional reverse extra-header)
  "Sort `*nnus-summary*' by criterion BY via daemon `view.sort'.
When REVERSE is non-nil, invert the order.  EXTRA-HEADER names the
target header when BY is \"extra\"."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((buf (current-buffer))
         (vid nnus-summary--view)
         (params (list :view vid
                       :by by
                       :reverse (if reverse t :false)
                       :case_fold (if case-fold-search t :false))))
    (when (and (stringp extra-header)
               (not (string-empty-p extra-header)))
      (setq params (plist-put params :header extra-header)))
    (setq nnus-summary--view-op-seq (1+ nnus-summary--view-op-seq))
    (if (nnus-summary--async-view-op-p)
        (let ((seq nnus-summary--view-op-seq))
          (setq nnus-summary--status "sorting...")
          (nnus-summary--repaint-header-in-place)
          (nnus-ipc-call-async
           "view.sort" params
           (lambda (res _blob)
             (when (and (buffer-live-p buf)
                        (eql vid (buffer-local-value
                                  'nnus-summary--view buf))
                        (eql seq (buffer-local-value
                                  'nnus-summary--view-op-seq buf)))
               (with-current-buffer buf
                 (setq nnus-summary--status nil)
                 (nnus-summary--apply-sort-result by res))))
           (lambda (err)
             (when (and (buffer-live-p buf)
                        (eql vid (buffer-local-value
                                  'nnus-summary--view buf))
                        (eql seq (buffer-local-value
                                  'nnus-summary--view-op-seq buf)))
               (with-current-buffer buf
                 (setq nnus-summary--status nil)
                 (nnus-summary--repaint-header-in-place)
                 (message "nnus: %s"
                          (or (plist-get err :msg)
                              (plist-get err :code)
                              "Sort failed"))))))
          nil)
      (let ((res (car (nnus-ipc-call "view.sort" params))))
        (nnus-summary--apply-sort-result by res)))))

;;;###autoload
(defun nnus-summary-sort-by-number (&optional reverse)
  "Sort `*nnus-summary*' by article number.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "number" reverse))

;;;###autoload
(defun nnus-summary-sort-by-most-recent-number (&optional reverse)
  "Sort `*nnus-summary*' by most recent article number.
In threaded mode, sorts descending by each thread's highest article
number; in flat mode, sorts ascending by article number.  With
prefix argument REVERSE, invert the order."
  (interactive "P")
  (nnus-summary--sort-by "most-recent-number" reverse))

;;;###autoload
(defun nnus-summary-sort-by-date (&optional reverse)
  "Sort `*nnus-summary*' by article date.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "date" reverse))

;;;###autoload
(defun nnus-summary-sort-by-most-recent-date (&optional reverse)
  "Sort `*nnus-summary*' by most recent article date.
In threaded mode, sorts descending by each thread's latest date; in
flat mode, sorts ascending by date.  With prefix argument REVERSE,
invert the order."
  (interactive "P")
  (nnus-summary--sort-by "most-recent-date" reverse))

;;;###autoload
(defun nnus-summary-sort-by-author (&optional reverse)
  "Sort `*nnus-summary*' alphabetically by author.
Honors `case-fold-search'.  With prefix argument REVERSE, invert."
  (interactive "P")
  (nnus-summary--sort-by "author" reverse))

;;;###autoload
(defun nnus-summary-sort-by-recipient (&optional reverse)
  "Sort `*nnus-summary*' alphabetically by recipient.
Articles without a stored `To' header are always placed last.
Honors `case-fold-search'.  With prefix argument REVERSE, invert."
  (interactive "P")
  (nnus-summary--sort-by "recipient" reverse))

;;;###autoload
(defun nnus-summary-sort-by-subject (&optional reverse)
  "Sort `*nnus-summary*' by subject ignoring `Re:' prefixes.
Honors `case-fold-search'.  With prefix argument REVERSE, invert."
  (interactive "P")
  (nnus-summary--sort-by "subject" reverse))

;;;###autoload
(defun nnus-summary-sort-by-lines (&optional reverse)
  "Sort `*nnus-summary*' by article line count.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "lines" reverse))

;;;###autoload
(defun nnus-summary-sort-by-chars (&optional reverse)
  "Sort `*nnus-summary*' by article byte size.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "chars" reverse))

;;;###autoload
(defun nnus-summary-sort-by-newsgroups (&optional reverse)
  "Sort `*nnus-summary*' alphabetically by newsgroups.
Derived from active group memberships for crossposted articles.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "newsgroups" reverse))

;;;###autoload
(defun nnus-summary-sort-by-extra (&optional reverse header)
  "Sort `*nnus-summary*' by an extra header.
Prompts for HEADER from `nnus-summary-extra-headers' when called
interactively.  Articles without the header are always placed last.
With prefix argument REVERSE, sort present rows in reverse order."
  (interactive
   (let* ((hdrs (or nnus-summary-extra-headers '("To" "Cc" "Keywords")))
          (hdr (completing-read "Sort by extra header: "
                                hdrs nil nil nil nil (car hdrs))))
     (list current-prefix-arg hdr)))
  (let ((h (string-trim (or header ""))))
    (when (string-empty-p h)
      (user-error "No extra header specified"))
    (nnus-summary--sort-by "extra" reverse h)))

;;;###autoload
(defun nnus-summary-sort-by-marks (&optional reverse)
  "Sort `*nnus-summary*' by primary article mark.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "marks" reverse))

;;;###autoload
(defun nnus-summary-sort-by-random (&optional reverse)
  "Sort `*nnus-summary*' into a pseudorandom order.
With prefix argument REVERSE, invert the shuffled order."
  (interactive "P")
  (nnus-summary--sort-by "random" reverse))

;;;###autoload
(defun nnus-summary-sort-by-original (&optional _reverse)
  "Restore the initial default Summary sort order."
  (interactive "P")
  (nnus-summary--sort-by "original" nil))

;;;; Persistent articles, Agent controls, and local expiry

(defun nnus-summary--persist-articles (to-persistent &optional arg)
  "Migrate Process/Prefix articles to or from `Pool::Persistent'.
When TO-PERSISTENT is non-nil, move articles into the persistent
pool (`*'); otherwise move them back to cache (`M-*').  Prefix ARG
follows Gnus Process/Prefix rules."
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary--work-targets arg))
         (used-process (and (plist-get targets :process)
                            (> nnus-summary--process-count 0)))
         (method (if to-persistent "article.persist" "article.unpersist"))
         (sync-p (and (fboundp 'nnus-ipc-should-wait-p)
                      (nnus-ipc-should-wait-p t nil)))
         (res (car (nnus-ipc-call
                    method
                    (list :view nnus-summary--view
                          :targets targets
                          :clear_process t
                          :sync (if sync-p t :false)))))
         (resolved (or (plist-get res :resolved) []))
         (migrated (or (plist-get res :migrated) 0))
         (already (or (plist-get res :already) 0))
         (skipped (or (plist-get res :skipped) 0))
         (pending (or (plist-get res :pending_fetch) 0))
         (job (plist-get res :job)))
    (when (use-region-p)
      (deactivate-mark))
    (when used-process
      (setq nnus-summary--process-count 0)
      (nnus-summary--apply-local-mflags
       'all
       (lambda (mf)
         (logand mf (lognot nnus-summary--mflag-processable))))
      (nnus-summary--repaint-footer-in-place))
    (when (and (> migrated 0) (> (length resolved) 0))
      (if (and (= skipped 0) (= pending 0))
          (nnus-summary--apply-local-mflags
           resolved
           (lambda (mf)
             (if to-persistent
                 (logior mf
                         nnus-summary--mflag-persistent
                         nnus-summary--mflag-fetched)
               (logand mf (lognot nnus-summary--mflag-persistent)))))
        (nnus-summary--refresh-visible-from-daemon)))
    (when (and (> pending 0) job)
      (setq nnus-summary--sync-job job
            nnus-summary--status (format "persisting #%d..." job))
      (nnus-summary--repaint-header-in-place))
    (when (not used-process)
      (let ((step (if arg (prefix-numeric-value arg) 1)))
        (when (/= step 0)
          (nnus-summary-next-line step))))
    (if (> pending 0)
        (message "Persisting %d article%s in background%s%s"
                 pending (if (= pending 1) "" "s")
                 (if job (format " (job #%d)" job) "")
                 (if (> migrated 0)
                     (format " (%d local done)" migrated)
                   ""))
      (message "%s %d article%s%s%s"
               (if to-persistent "Persisted" "Unpersisted")
               migrated
               (if (= migrated 1) "" "s")
               (if (> already 0)
                   (format " (%d already)" already)
                 "")
               (if (> skipped 0)
                   (format " (%d skipped)" skipped)
                 "")))
    res))

;;;###autoload
(defun nnus-cache-enter-article (&optional n)
  "Persist the next N (or process-marked) articles (`*')."
  (interactive "P")
  (nnus-summary--persist-articles t n))

;;;###autoload
(defun nnus-cache-remove-article (&optional n)
  "Remove the next N (or process-marked) articles from persistent (`M-*')."
  (interactive "P")
  (nnus-summary--persist-articles nil n))

;;;###autoload
(defun nnus-summary-limit-include-cached ()
  "Limit `*nnus-summary*' to persistent (`*') articles (`/ *')."
  (interactive)
  (plist-get (nnus-summary--limit-push "persistent") :removed))

;;;###autoload
(defun nnus-summary-insert-cached-articles ()
  "Insert all persistent (`*') articles for this group (`Y c')."
  (interactive)
  (let ((prev nnus-summary--total))
    (condition-case nil
        (let* ((res (nnus-summary--limit-push "include-persistent"))
               (added (max 0 (- nnus-summary--total prev))))
          (when res
            (if (> added 0)
                (message "Inserted %d persistent article%s"
                         added (if (= added 1) "" "s"))
              (message
               "No additional persistent articles for this group")))
          res)
      (user-error
       (message "No persistent articles for this group")
       nil))))

;;;###autoload
(defun nnus-summary-expire-thread ()
  "Mark all articles in the current subthread as expirable (`T E')."
  (interactive)
  (nnus-summary-kill-thread 0))

(defun nnus-summary--run-expire (now)
  "Run local cache expiry and compaction for this group.
When NOW is non-nil, expire `E'-marked articles immediately."
  (unless nnus-summary--gid
    (user-error "No active summary group"))
  (let* ((res (car (nnus-ipc-call
                    "expire.run"
                    (list :groups (vector nnus-summary--gid)
                          :now (if now t :false)
                          :compact t
                          :sync :false))))
         (job (plist-get res :job)))
    (when job
      (setq nnus-summary--sync-job job
            nnus-summary--status
            (format "expiring #%d..." job))
      (nnus-summary--repaint-header-in-place))
    (message "Started local expiry for %s%s"
             nnus-summary--group-name
             (if job (format " (job #%d)" job) ""))
    res))

;;;###autoload
(defun nnus-summary-expire-articles ()
  "Run local cache expiry and compaction for the current group (`B e')."
  (interactive)
  (nnus-summary--run-expire nil))

;;;###autoload
(defun nnus-summary-expire-articles-now ()
  "Immediately expire `E'-marked local articles in this group (`B C-M-e')."
  (interactive)
  (when (or nnus-expert-user
            (not (called-interactively-p 'interactive))
            (yes-or-no-p
             (format "Expire all E-marked articles in %s now? "
                     nnus-summary--group-name)))
    (nnus-summary--run-expire t)))

;;;###autoload
(defun nnus-agent-mark-article (&optional n)
  "Mark the next N articles as downloadable (`%') (`J #')."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "downloadable" nil))

;;;###autoload
(defun nnus-agent-unmark-article (&optional n)
  "Remove the downloadable (`%') mark from the next N articles (`J M-#')."
  (interactive "p")
  (nnus-summary--mark-forward (or n 1) "undownloadable" nil))

;;;###autoload
(defun nnus-agent-toggle-mark (&optional n)
  "Toggle the downloadable (`%') mark on the next N articles (`@')."
  (interactive "p")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let* ((count (or n 1))
         (dir (if (< count 0) -1 1)))
    (dotimes (_ (abs count))
      (let ((aid (nnus-summary--aid-at-point))
            (row (nnus-summary--row-at-point)))
        (unless (and aid row)
          (user-error "No article on current line"))
        (let* ((mf (nnus-summary--row-mflags row))
               (is-dl (/= (logand mf nnus-summary--mflag-downloadable) 0))
               (op (if is-dl "undownloadable" "downloadable")))
          (nnus-summary--apply-marks-rpc op (list :current aid))
          (nnus-summary-next-line dir))))))

;;;###autoload
(defun nnus-agent-catchup ()
  "Mark all unhandled unread articles in this group as read (`J c').
Spares persistent, fetched, downloadable, ticked, and dormant articles."
  (interactive)
  (let* ((res (nnus-summary--apply-marks-rpc "read" nil "unhandled"))
         (cnt (length (or (plist-get res :resolved) []))))
    (message "Marked %d unhandled article%s as read"
             cnt (if (= cnt 1) "" "s"))
    cnt))

(defun nnus-summary--dispatch-agent-fetch (params label)
  "Dispatch non-blocking `agent.fetch' with PARAMS and status LABEL."
  (let* ((res (car (nnus-ipc-call "agent.fetch" params)))
         (job (plist-get res :job))
         (planned (or (plist-get res :planned) 0)))
    (if (= planned 0)
        (message "Agent fetch (%s): no unfetched articles" label)
      (when job
        (setq nnus-summary--sync-job job
              nnus-summary--status
              (format "agent-fetch #%d (%d)" job planned))
        (nnus-summary--repaint-header-in-place))
      (message "Started Agent fetch (%s) for %d article%s%s"
               label planned (if (= planned 1) "" "s")
               (if job (format " (job #%d)" job) "")))
    res))

;;;###autoload
(defun nnus-agent-summary-fetch-series (&optional arg)
  "Fetch process-marked (or prefix ARG) articles into local cache (`J s')."
  (interactive "P")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (let ((targets (nnus-summary--work-targets arg)))
    (nnus-summary--dispatch-agent-fetch
     (list :view nnus-summary--view :targets targets :sync :false)
     "series")))

;;;###autoload
(defun nnus-agent-summary-fetch-group ()
  "Fetch all downloadable (`%') articles in this group (`J u')."
  (interactive)
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (nnus-summary--dispatch-agent-fetch
   (list :view nnus-summary--view :downloadable_only t :sync :false)
   "downloadable"))

;;;###autoload
(defun nnus-agent-fetch-group (&optional all)
  "Fetch policy-eligible unfetched articles in this group (`J S').
With prefix argument ALL, fetch all unfetched articles in the view."
  (interactive "P")
  (unless nnus-summary--view
    (user-error "No active summary view"))
  (nnus-summary--dispatch-agent-fetch
   (list :view nnus-summary--view
         :all (if all t :false)
         :sync :false)
   (if all "all" "policy")))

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
  (setq-local cursor-type 'bar)
  (setq-local nnus-window-capture-anchor-function
              #'nnus-summary--capture-anchor)
  (setq-local nnus-window-restore-anchor-function
              #'nnus-summary--restore-anchor)
  (add-hook 'window-size-change-functions
            #'nnus-summary--on-resize nil t)
  (add-hook 'nnus-ipc-event-functions #'nnus-summary--handle-event)
  (add-hook 'kill-buffer-hook #'nnus-summary--on-kill nil t))

(when (fboundp 'nnus-article-install-delegation)
  (nnus-article-install-delegation))

(provide 'nnus-summary)
;;; nnus-summary.el ends here
