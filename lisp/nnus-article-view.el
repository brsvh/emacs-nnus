;;; nnus-article-view.el --- State and IPC lifecycle for nnus-article -*- lexical-binding: t; -*-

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

;; Core customization options, buffer-local document state, daemon
;; payload materialization, asynchronous `article.get' / embedded HTML
;; fetching, and resize/theme/kill lifecycle hooks for
;; `*nnus-article*'.
;;
;; TextUI block widgets and frame assembly live in
;; `nnus-article-widgets.el'; washing and display toggle commands live
;; in `nnus-article-wash.el'; major mode, keymap, MIME backend
;; registration, and Summary key delegation live in `nnus-article.el'.

;;; Code:

(require 'cl-lib)
(require 'nnus-article-format)
(require 'nnus-article-html)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)

;;;; Customization options and hooks

(defcustom nnus-article-display-buttonized t
  "When non-nil, highlight URLs and fold toggles as clickable buttons."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-fold-quotes t
  "When non-nil, initially fold long contiguous quoted passages."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-max-inline-bytes (* 1024 1024)
  "Byte threshold above which text or diff parts start folded."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 1024))
  :group 'nnus-article)

(defcustom nnus-article-max-diff-fontify-lines 2000
  "Maximum lines of a diff part highlighted synchronously."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 0))
  :group 'nnus-article)

(defcustom nnus-article-image-max-rows 20
  "Maximum text rows allocated to an inline image part."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 1))
  :group 'nnus-article)

(defcustom nnus-article-truncate-lines t
  "Keep `truncate-lines' enabled in `*nnus-article*' for raw diffs."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-date-user-format "%a, %b %d %Y %T %Z"
  "Time format string used by `nnus-article-date-user' (`W T s')."
  :type 'string
  :group 'nnus-article)

(defcustom nnus-article-verbose-headers nil
  "When non-nil, permanently display all RFC 5322 headers (`W v')."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-emphasize nil
  "When non-nil, highlight `*bold*', `/italic/', and `_underline_'."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-proportional-fonts nil
  "When non-nil, use proportional fonts for rendered HTML prose."
  :type 'boolean
  :group 'nnus-article)

(defun nnus-article--set-visible-headers (sym val)
  "Validate and set `nnus-article-visible-headers' SYM to VAL."
  (unless (and (listp val)
               (cl-every (lambda (s)
                           (and (stringp s) (not (string-empty-p s))))
                         val))
    (user-error "%s must be a list of non-empty header names" sym))
  (set-default sym val))

(defcustom nnus-article-visible-headers
  '("From" "To" "Cc" "Newsgroups" "Reply-To" "Followup-To"
    "Mail-Followup-To" "Subject" "Date" "X-Nnus-Feed-Link"
    "Archived-At")
  "Ordered list of RFC 5322 header fields shown in standard mode.
Headers appear in this order when `nnus-article-verbose-headers' is
nil.  Using `nnus-summary-toggle-header' shows all headers."
  :type '(repeat string)
  :set #'nnus-article--set-visible-headers
  :group 'nnus-article)

(defun nnus-article--set-boring-headers (sym val)
  "Validate and set `nnus-article-boring-headers' SYM to VAL."
  (let ((allowed '(empty reply-to followup-to)))
    (unless (and (listp val)
                 (cl-every (lambda (x) (memq x allowed)) val))
      (user-error "%s entries must be among %S (got %S)"
                  sym allowed val)))
  (set-default sym val))

(defcustom nnus-article-boring-headers
  '(empty reply-to followup-to)
  "Redundant header categories hidden automatically in standard mode.
`empty' hides headers with empty values, `reply-to' hides a Reply-To
identical to From, and `followup-to' hides a Followup-To identical
to Newsgroups.  Ignored when displaying all headers."
  :type '(repeat (choice (const :tag "Empty values" empty)
                         (const :tag "Duplicate Reply-To" reply-to)
                         (const :tag "Duplicate Followup-To"
                                followup-to)))
  :set #'nnus-article--set-boring-headers
  :group 'nnus-article)

(defcustom nnus-article-show-header-attachments t
  "When non-nil, show clickable attachment pills below the headers.
Applies automatically when an article has attachments or feed
enclosures; `W M h' still toggles the pill bar per article."
  :type 'boolean
  :group 'nnus-article)

(defun nnus-article--set-max-prose-width (sym val)
  "Validate and set `nnus-article-max-prose-width' SYM to VAL."
  (unless (or (null val)
              (and (integerp val) (>= val 40) (<= val 200)))
    (user-error
     "%s must be nil or an integer between 40 and 200 (got %S)"
     sym val))
  (set-default sym val))

(defcustom nnus-article-max-prose-width 92
  "Maximum soft-wrap column width for prose on graphic frames.
Leaves breathing room on the right in wide windows while keeping
text left-aligned.  Set to nil for full window width; ignored on
TTY frames."
  :type '(choice (const :tag "Full window width" nil)
                 integer)
  :set #'nnus-article--set-max-prose-width
  :group 'nnus-article)

(defcustom nnus-article-quote-bar t
  "When non-nil, render GUI quote prefixes as tiered vertical bars.
On text terminals, quoted passages always retain ASCII `>' markers."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-html-renderer 'auto
  "Preferred renderer for `text/html' article parts.
`auto' prefers sibling plain text when present, uses embedded
`xwidget-webkit' for rich HTML on graphic frames, and uses `shr' or
plain text for simple HTML.  `webkit', `shr', and `text' request
those renderers with automatic fallback when unavailable."
  :type '(choice (const :tag "Automatic three-tier routing" auto)
                 (const :tag "Embedded xwidget-webkit" webkit)
                 (const :tag "Built-in shr" shr)
                 (const :tag "Daemon plain text" text))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(auto webkit shr text)))
  :group 'nnus-article)

(defcustom nnus-article-xwidget-max-height-ratio 0.72
  "Maximum embedded HTML widget height as a fraction of window height.
Short HTML documents shrink to fit with zero internal scrollbar;
longer documents cap at this ratio so `SPC' and `DEL' scroll them
smoothly before paging the buffer."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-range sym val 0.35 0.95))
  :group 'nnus-article)

(defcustom nnus-article-block-remote-images t
  "Remote image privacy policy for rendered HTML parts.
When t (the default), block remote images across all backends and
display a privacy banner with one-key `W D W' per-article override.
When `feed-only-allow', permit non-tracking remote images on Web
Feeds while blocking other backends.  When nil, allow non-tracking
remote images by default.  Tracking pixels are always stripped."
  :type '(choice (const :tag "Block across all backends" t)
                 (const :tag "Allow on Web Feeds only"
                        feed-only-allow)
                 (const :tag "Allow non-tracking remote images" nil))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(t nil feed-only-allow)))
  :group 'nnus-article)

(defcustom nnus-article-html-dark-mode 'theme
  "Default background styling for embedded HTML under dark themes.
`theme' injects live dark colors derived from the active Emacs
theme.  `paper' defaults to a high-contrast light paper background
for marketing newsletters.  Per-article toggling is always available."
  :type '(choice (const :tag "Match active Emacs theme" theme)
                 (const :tag "Light paper background" paper))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(theme paper)))
  :group 'nnus-article)

(defcustom nnus-article-suspicious-header-check t
  "When non-nil, warn on spoofed display names, Bidi overrides, or IDN.
Inspects visible headers and displays a soft-wrapped warning banner
beneath the header card when suspicious patterns are detected."
  :type 'boolean
  :group 'nnus-article)

(defcustom nnus-article-header-style 'card
  "Visual layout style for RFC 5322 headers in `*nnus-article*'.
`card' renders headers over `nnus-article-header-card' with a subtle
horizontal rule.  `compact' renders a rule without card background.
`classic' renders plain headers separated by a blank line."
  :type '(choice (const :tag "Header card" card)
                 (const :tag "Compact rule" compact)
                 (const :tag "Classic plain" classic))
  :set (lambda (sym val)
         (nnus-util-set-choice sym val '(card compact classic)))
  :group 'nnus-article)

(defcustom nnus-article-quote-fold-lines 8
  "Minimum line count before quoted blocks fold automatically.
Honored when `nnus-article-fold-quotes' is non-nil; explicit citation
hiding (`W W c') still folds shorter quoted blocks."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 1))
  :group 'nnus-article)

(defun nnus-article--set-default-wash (sym val)
  "Validate and set `nnus-article-default-wash' SYM to VAL."
  (unless (and (listp val) (cl-every #'symbolp val))
    (user-error "%s must be a list of wash symbols" sym))
  (set-default sym val))

(defcustom nnus-article-default-wash nil
  "List of washing symbols applied automatically when opening articles.
Supported symbols include `hide-signature', `hide-citation',
`strip-cr', `strip-blank-lines', `collapse-blank-lines', `strip-ansi',
`stop-page-breaking', `hide-list-identifiers', `deuglify-smartquotes',
`unfold-headers', `emphasize', and `header-attachments'."
  :type '(repeat symbol)
  :set #'nnus-article--set-default-wash
  :group 'nnus-article)

(defvar nnus-article-prepare-hook nil
  "Normal hook run in `*nnus-article*' after rendering an article.")

(defvar nnus-article-selected-functions nil
  "Abnormal hook run after `article.get' returns for a Summary buffer.
Each function receives `(SUMMARY-BUF AID RESULT)'.")

(defvar nnus-article-summary-context-function nil
  "Callback resolving active Summary context for article commands.
Called with `(SUMMARY-HINT AID-HINT)' and returns a plist with keys
`:summary', `:aid', `:view', `:group', and `:fetched-p'.")

(defvar nnus-article-mode-handler nil
  "Major mode callback registered by the top-level Article module.")

(defvar nnus-article-render-handler nil
  "Top-level TextUI render callback registered by the widget layer.")

(defvar nnus-article-sync-header-line-handler nil
  "Header-line sync callback registered by the widget layer.")

(defvar nnus-article-action-handler nil
  "Inline toolbar and banner action callback registered by wash layer.")

(defvar nnus-article-refer-handler nil
  "Message-ID referral callback registered by `nnus-article'.")

(defvar nnus-article-buffer-name "*nnus-article*"
  "Name of the nnus Article buffer.")

;;;; Buffer-local Article state

(cl-defstruct (nnus-article-state
               (:constructor nnus-article-make-state)
               (:conc-name nnus-article-state-)
               (:copier nil))
  "Internal per-buffer display and payload state for `*nnus-article*'."
  (residency 0)
  (headers-mode 'standard)
  (raw-mode nil)
  (charset nil)
  (wash nil)
  (prefer nil)
  (date-epoch nil)
  (date-user-p nil)
  (mime-class 0)
  (emphasis-p nil)
  (buttonize-body t)
  (buttonize-headers nil)
  (header-attachments nil)
  (show-images t)
  (mime-buttons-all nil)
  (inlined-parts nil)
  (pending-att-spans nil)
  (headers nil)
  (parts nil)
  (urls nil)
  (thread-info nil)
  (xref nil)
  (fetched-remote nil)
  (revisions nil)
  (html-renderer nil)
  (html-paper-p nil)
  (remote-images-override nil)
  (html-embeds nil)
  (layout-meta nil)
  (last-width nil)
  (resize-timer nil)
  (request-seq 0))

(defvar-local nnus-article--doc nil
  "Buffer-local `nnus-article-state' struct for `*nnus-article*'.")

(defsubst nnus-article-doc (&optional buffer)
  "Return `nnus-article-state' for BUFFER (creating it when nil)."
  (if buffer
      (with-current-buffer buffer
        (or nnus-article--doc
            (setq nnus-article--doc (nnus-article-make-state))))
    (or nnus-article--doc
        (setq nnus-article--doc (nnus-article-make-state)))))

(defvar-local nnus-article--summary nil
  "Paired `*nnus-summary*' buffer for this article buffer.")

(defvar-local nnus-article--aid nil
  "Global article ID (`aid') currently displayed, or nil.")

(defvar-local nnus-article--status nil
  "Optional status or error banner shown instead of article parts.")

(defvar-local nnus-article--highlight-headers t
  "Non-nil when RFC 5322 headers receive semantic faces (`W H h').")

(defvar-local nnus-article--highlight-citation t
  "Non-nil when cited blocks receive quote faces (`W H c').")

(defvar-local nnus-article--highlight-signature t
  "Non-nil when signature blocks receive signature face (`W H s').")

;;;; Public state accessors and shared helpers

(defun nnus-article-summary (&optional buffer)
  "Return the paired Summary buffer slot of BUFFER (default current)."
  (if buffer
      (buffer-local-value 'nnus-article--summary buffer)
    nnus-article--summary))

(defun nnus-article-status (&optional buffer)
  "Return the active status banner string of BUFFER (default current)."
  (if buffer
      (buffer-local-value 'nnus-article--status buffer)
    nnus-article--status))

(defun nnus-article-highlight-headers-p ()
  "Return non-nil when header highlighting is enabled in current buffer."
  nnus-article--highlight-headers)

(defun nnus-article-highlight-citation-p ()
  "Return non-nil when citation highlighting is enabled in buffer."
  nnus-article--highlight-citation)

(defun nnus-article-highlight-signature-p ()
  "Return non-nil when signature highlighting is enabled in buffer."
  nnus-article--highlight-signature)

(defun nnus-article-set-highlight (which flag)
  "Set highlight toggle WHICH (`headers', `citation', `signature', `all').
Updates the corresponding buffer-local highlight flag(s) to FLAG."
  (pcase which
    ('headers (setq nnus-article--highlight-headers flag))
    ('citation (setq nnus-article--highlight-citation flag))
    ('signature (setq nnus-article--highlight-signature flag))
    ('all (setq nnus-article--highlight-headers flag
                nnus-article--highlight-citation flag
                nnus-article--highlight-signature flag))))

(defun nnus-article-current-aid (&optional buffer)
  "Return the displayed article ID in BUFFER (default `*nnus-article*')."
  (let ((buf (or buffer (get-buffer nnus-article-buffer-name))))
    (and (buffer-live-p buf)
         (buffer-local-value 'nnus-article--aid buf))))

(defun nnus-article-ready-p (&optional buffer)
  "Return non-nil when BUFFER (default `*nnus-article*') is ready."
  (let ((buf (or buffer (get-buffer nnus-article-buffer-name))))
    (and (buffer-live-p buf)
         (null (buffer-local-value 'nnus-article--status buf)))))

(defun nnus-article-headers-mode (&optional buffer)
  "Return header mode of BUFFER (default `*nnus-article*')."
  (let ((buf (or buffer (get-buffer nnus-article-buffer-name))))
    (if (buffer-live-p buf)
        (nnus-article-state-headers-mode (nnus-article-doc buf))
      (if nnus-article-verbose-headers 'all 'standard))))

(defun nnus-article-collect-urls ()
  "Return the ordered list of URLs collected from `*nnus-article*'."
  (let ((buf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (reverse (nnus-article-state-urls (nnus-article-doc)))))))

(defun nnus-article-set-buttonize-body (flag)
  "Update body buttonizing to FLAG in `*nnus-article*' and refresh."
  (when-let* ((abuf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p abuf)
      (with-current-buffer abuf
        (setf (nnus-article-state-buttonize-body (nnus-article-doc))
              flag))
      (nnus-article-refresh abuf t))))

(defun nnus-article-summary-context (&optional sum-hint aid-hint)
  "Query `nnus-article-summary-context-function' with SUM-HINT, AID-HINT."
  (when (functionp nnus-article-summary-context-function)
    (funcall nnus-article-summary-context-function sum-hint aid-hint)))

(defun nnus-article-summary-buffer ()
  "Return the paired live Summary buffer, or nil."
  (or (and (buffer-live-p nnus-article--summary) nnus-article--summary)
      (plist-get (nnus-article-summary-context nnus-article--summary nil)
                 :summary)))

(defun nnus-article-effective-html-renderer (part &optional doc)
  "Return effective HTML renderer symbol for PART using DOC overrides."
  (let* ((st (or doc (nnus-article-doc)))
         (pref (or (nnus-article-state-html-renderer st)
                   nnus-article-html-renderer))
         (raw-p (nnus-article-state-raw-mode st))
         (hsrc-p (eq (plist-get (nnus-article-state-wash st) :html_source)
                     t)))
    (nnus-article-html-choose-renderer part pref raw-p hsrc-p)))

(defun nnus-article-block-remote-images-p (&optional doc)
  "Return non-nil when remote HTML images are blocked for DOC."
  (let* ((st (or doc (nnus-article-doc)))
         (sctx (nnus-article-summary-context
                nnus-article--summary nnus-article--aid)))
    (nnus-article-html-block-remote-p
     nnus-article-block-remote-images
     (plist-get sctx :server-kind)
     (nnus-article-state-remote-images-override st))))

(defun nnus-article-plist-delete (plist key)
  "Return a copy of PLIST with KEY and its value removed."
  (let ((out nil)
        (tail plist))
    (while tail
      (let ((k (car tail))
            (v (cadr tail)))
        (unless (eq k key)
          (setq out (cons v (cons k out)))))
      (setq tail (cddr tail)))
    (nreverse out)))

;;;; Refresh, payload materialization, and IPC fetch

(defun nnus-article-refresh (&optional buffer preserve-pos)
  "Refresh `*nnus-article*' BUFFER while keeping undo disabled.
Deterministically cleans up live embedded `xwidget' objects before
re-rendering.  When PRESERVE-POS is non-nil, keep buffer point and
window start."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (nnus-article-html-cleanup-buffer buf)
        (let* ((old-pt (and preserve-pos (point)))
               (win (get-buffer-window buf t))
               (old-ws (and preserve-pos (window-live-p win)
                            (window-start win))))
          (buffer-disable-undo)
          (textui-refresh buf)
          (buffer-disable-undo)
          (let ((target (if old-pt
                            (min old-pt (point-max))
                          (point-min))))
            (goto-char target)
            (when (and (window-live-p win)
                       (eq (window-buffer win) buf))
              (set-window-point win target)
              (set-window-start
               win
               (if old-ws
                   (min old-ws (point-max))
                 (point-min))))))))))

(defun nnus-article--read-staged-utf8 (file)
  "Read UTF-8 text from daemon-staged FILE."
  (with-temp-buffer
    (let ((coding-system-for-read 'utf-8-unix))
      (insert-file-contents file))
    (buffer-substring-no-properties (point-min) (point-max))))

(defun nnus-article--slice-blob-utf8 (blob slice)
  "Decode `[OFFSET LEN]' SLICE of unibyte BLOB as UTF-8 text."
  (let ((off (aref slice 0))
        (len (aref slice 1)))
    (if (and (stringp blob)
             (>= off 0)
             (>= len 0)
             (<= (+ off len) (string-bytes blob)))
        (decode-coding-string
         (substring blob off (+ off len))
         'utf-8-unix)
      "")))

(defun nnus-article--decode-html-meta (hm)
  "Normalize raw wire `:html_meta' plist HM into Elisp keys, or nil."
  (when (listp hm)
    (list :rich (eq (plist-get hm :rich) t)
          :has-plain-alt (eq (plist-get hm :has_plain_alt) t)
          :remote-images (or (plist-get hm :remote_images) 0)
          :tracking-pixels (or (plist-get hm :tracking_pixels) 0)
          :remote-domains (plist-get hm :remote_domains)
          :cid-images (or (plist-get hm :cid_images) 0))))

(defun nnus-article--decode-parts
    (raw-parts blob raw-mode &optional hide-citation)
  "Materialize wire RAW-PARTS and BLOB into display part plists.
When RAW-MODE is non-nil, tag text parts as verbatim raw source.
HIDE-CITATION controls whether quote parts honor explicit folding."
  (let ((out nil)
        (force-hide (member hide-citation
                            '("all" "maybe" "followups"))))
    (seq-doseq (wp raw-parts)
      (let* ((pid (plist-get wp :id))
             (kind (if raw-mode "raw" (or (plist-get wp :kind) "text")))
             (mime (or (plist-get wp :mime) "text/plain"))
             (fold (eq (plist-get wp :fold) t))
             (bytes (or (plist-get wp :bytes) 0))
             (lines (plist-get wp :lines))
             (file (plist-get wp :file))
             (bslice (plist-get wp :blob))
             (text
              (cond
               ((or (equal kind "image") (equal kind "attachment")) nil)
               ((and (stringp file) (file-readable-p file))
                (nnus-article--read-staged-utf8 file))
               ((and (vectorp bslice) (= (length bslice) 2))
                (nnus-article--slice-blob-utf8 blob bslice))
               (t "")))
             (oversized (and (stringp text)
                             (> bytes nnus-article-max-inline-bytes)))
             (long-quote (and (equal kind "quote")
                              (or (null lines)
                                  (>= lines
                                      nnus-article-quote-fold-lines))))
             (collapsible (or (and (equal kind "quote")
                                   (or fold long-quote))
                              oversized))
             (collapsed (or (and (equal kind "quote")
                                 (or (and fold force-hide)
                                     (and fold
                                          nnus-article-fold-quotes
                                          long-quote)))
                            oversized)))
        (push (list :id pid
                    :kind kind
                    :mime mime
                    :name (plist-get wp :name)
                    :depth (plist-get wp :depth)
                    :fold fold
                    :collapsible collapsible
                    :collapsed collapsed
                    :code-wrapped nil
                    :bytes bytes
                    :lines lines
                    :w (plist-get wp :w)
                    :h (plist-get wp :h)
                    :file file
                    :html-meta
                    (nnus-article--decode-html-meta
                     (plist-get wp :html_meta))
                    :undownloaded (eq (plist-get wp :undownloaded) t)
                    :text text)
              out)))
    (nreverse out)))

(defun nnus-article--default-wash-plist ()
  "Translate `nnus-article-default-wash' symbols into a wire wash plist."
  (let ((w nil))
    (dolist (sym nnus-article-default-wash)
      (pcase sym
        ('hide-signature (setq w (plist-put w :hide_signature t)))
        ('hide-citation (setq w (plist-put w :hide_citation "all")))
        ('strip-cr (setq w (plist-put w :strip_cr t)))
        ('strip-blank-lines
         (setq w (plist-put w :strip_blank_lines t)))
        ('collapse-blank-lines
         (setq w (plist-put w :collapse_blank_lines t)))
        ('strip-ansi (setq w (plist-put w :strip_ansi t)))
        ('stop-page-breaking
         (setq w (plist-put w :stop_page_breaking t)))
        ('hide-list-identifiers
         (setq w (plist-put w :hide_list_identifiers t)))
        ('deuglify-smartquotes
         (setq w (plist-put w :deuglify-smartquotes t)))
        ('unfold-headers (setq w (plist-put w :unfold_headers t)))))
    w))

(defun nnus-article-reset-transient-state ()
  "Reset per-article washing and display toggles in current buffer."
  (let ((doc (nnus-article-doc)))
    (setf (nnus-article-state-wash doc)
          (nnus-article--default-wash-plist)
          (nnus-article-state-prefer doc) nil
          (nnus-article-state-date-user-p doc) nil
          (nnus-article-state-headers-mode doc)
          (if nnus-article-verbose-headers 'all 'standard)
          (nnus-article-state-raw-mode doc) nil
          (nnus-article-state-charset doc) nil
          nnus-article--highlight-headers t
          nnus-article--highlight-citation t
          nnus-article--highlight-signature t
          (nnus-article-state-emphasis-p doc)
          (or nnus-article-emphasize
              (memq 'emphasize nnus-article-default-wash))
          (nnus-article-state-buttonize-body doc)
          nnus-article-display-buttonized
          (nnus-article-state-buttonize-headers doc) nil
          (nnus-article-state-header-attachments doc)
          (or nnus-article-show-header-attachments
              (and (memq 'header-attachments nnus-article-default-wash)
                   t))
          (nnus-article-state-show-images doc) t
          (nnus-article-state-mime-buttons-all doc) nil
          (nnus-article-state-inlined-parts doc) nil
          (nnus-article-state-html-renderer doc) nil
          (nnus-article-state-html-paper-p doc)
          (eq nnus-article-html-dark-mode 'paper)
          (nnus-article-state-remote-images-override doc) nil
          (nnus-article-state-html-embeds doc) nil)))

(defun nnus-article--wire-wash (wash)
  "Build wire-ready `:wash' plist from buffer WASH plist, or nil."
  (when wash
    (let ((copy (copy-sequence wash)))
      (when (member (plist-get copy :date) '("local" "iso" "english"))
        (setq copy (plist-put copy :tz_offset_secs
                              (or (car (current-time-zone)) 0))))
      (when (and (or (eq (plist-get copy :fill_cited) t)
                     (eq (plist-get copy :fill_long_lines) t))
                 (null (plist-get copy :fill_column)))
        (setq copy (plist-put copy :fill_column
                              (max 24 (min 500 (or fill-column 70))))))
      copy)))

(defun nnus-article-ensure-buffer (summary-buf)
  "Ensure `*nnus-article*' is open in its role window for SUMMARY-BUF.
Preserves the caller's selected window."
  (let ((caller-win (selected-window))
        (existing (get-buffer nnus-article-buffer-name)))
    (if (and (buffer-live-p existing)
             (nnus-window-find-role 'article))
        (progn
          (with-current-buffer existing
            (setq nnus-article--summary summary-buf))
          existing)
      (let ((buf (nnus-window-open-role
                  'article nnus-article-buffer-name
                  nnus-article-mode-handler
                  nnus-article-render-handler
                  nil)))
        (with-current-buffer buf
          (setq nnus-article--summary summary-buf))
        (when (window-live-p caller-win)
          (select-window caller-win))
        buf))))

(defun nnus-article--apply-result
    (buf summary-buf aid res blob headers-mode raw-mode charset
         &optional wash prefer preserve-pos skip-select-hook)
  "Apply `article.get' RES and BLOB for AID into BUF and SUMMARY-BUF.
Records HEADERS-MODE, RAW-MODE, CHARSET, WASH, and PREFER on BUF and
refreshes (keeping scroll position when PRESERVE-POS is non-nil).
Unless SKIP-SELECT-HOOK is non-nil, notifies
`nnus-article-selected-functions'."
  (unless skip-select-hook
    (run-hook-with-args 'nnus-article-selected-functions
                        summary-buf aid res))
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (nnus-article-html-cleanup-buffer buf)
      (let ((hide-cit (and wash (plist-get wash :hide_citation)))
            (doc (nnus-article-doc)))
        (setf nnus-article--summary summary-buf
              nnus-article--aid aid
              (nnus-article-state-residency doc)
              (or (plist-get res :state) 2)
              (nnus-article-state-mime-class doc)
              (or (plist-get res :mime_class) 0)
              (nnus-article-state-date-epoch doc)
              (plist-get res :date_epoch)
              (nnus-article-state-thread-info doc)
              (plist-get res :thread)
              (nnus-article-state-xref doc) (plist-get res :xref)
              (nnus-article-state-fetched-remote doc)
              (eq (plist-get res :fetched_remote) t)
              (nnus-article-state-revisions doc)
              (plist-get res :revisions)
              (nnus-article-state-headers-mode doc) headers-mode
              (nnus-article-state-raw-mode doc) (and raw-mode t)
              (nnus-article-state-charset doc) charset
              (nnus-article-state-wash doc) wash
              (nnus-article-state-prefer doc) prefer
              (nnus-article-state-headers doc)
              (append (or (plist-get res :headers) []) nil)
              (nnus-article-state-parts doc)
              (nnus-article--decode-parts
               (or (plist-get res :parts) []) blob raw-mode hide-cit)
              nnus-article--status nil)
        (nnus-article-refresh buf preserve-pos)
        (nnus-article-maybe-fetch-embed-html buf)
        (run-hooks 'nnus-article-prepare-hook)
        (when nnus-ui-use-header-line
          (force-mode-line-update))))))

(defun nnus-article--fetch-embed-part
    (buf aid seq pid allow-remote repair-p)
  "Request sanitized embedded HTML for AID part PID into BUF.
Drops stale replies when request sequence differs from SEQ.
ALLOW-REMOTE and REPAIR-P are forwarded to `nnus-mime-fetch-embed-html'."
  (nnus-mime-fetch-embed-html
   aid pid allow-remote
   (lambda (payload)
     (when (buffer-live-p buf)
       (with-current-buffer buf
         (let ((cur-doc (nnus-article-doc)))
           (when (and (eql nnus-article--aid aid)
                      (eql (nnus-article-state-request-seq cur-doc) seq))
             (let ((next (plist-put (copy-sequence payload)
                                    :allow-remote allow-remote))
                   (rest (assq-delete-all
                          pid (nnus-article-state-html-embeds cur-doc))))
               (setf (nnus-article-state-html-embeds cur-doc)
                     (cons (cons pid next) rest))
               (nnus-article-refresh buf t)))))))
   (lambda (_err)
     (when (buffer-live-p buf)
       (with-current-buffer buf
         (let ((cur-doc (nnus-article-doc)))
           (when (and (eql nnus-article--aid aid)
                      (eql (nnus-article-state-request-seq cur-doc) seq))
             (setf (nnus-article-state-html-embeds cur-doc)
                   (assq-delete-all
                    pid (nnus-article-state-html-embeds cur-doc))))))))
   repair-p))

(defun nnus-article-maybe-fetch-embed-html (buf)
  "Asynchronously fetch sanitized embedded HTML for parts in BUF.
Triggers `article.part' `embed-html' only for `html-text' parts whose
effective renderer is `webkit' or `shr' when a connected daemon is
available and the current remote-image mode is not already cached."
  (when (and (buffer-live-p buf)
             (fboundp 'nnus-ipc-connected-p)
             (nnus-ipc-connected-p))
    (with-current-buffer buf
      (let* ((doc (nnus-article-doc))
             (aid nnus-article--aid)
             (seq (nnus-article-state-request-seq doc))
             (allow-remote (not (nnus-article-block-remote-images-p doc)))
             (repair-p (eq (plist-get (nnus-article-state-wash doc)
                                      :repair_multipart)
                           t)))
        (when (integerp aid)
          (dolist (part (nnus-article-state-parts doc))
            (when (equal (plist-get part :kind) "html-text")
              (let* ((pid (plist-get part :id))
                     (eff (nnus-article-effective-html-renderer
                           part doc))
                     (cur (cdr (assq pid
                                     (nnus-article-state-html-embeds
                                      doc)))))
                (when (and (integerp pid)
                           (memq eff '(webkit shr))
                           (not (and cur
                                     (eq (plist-get cur :allow-remote)
                                         allow-remote))))
                  (let ((alist (assq-delete-all
                                pid
                                (nnus-article-state-html-embeds doc))))
                    (setf (nnus-article-state-html-embeds doc)
                          (cons (cons pid
                                      (list :pending t
                                            :allow-remote allow-remote))
                                alist)))
                  (nnus-article--fetch-embed-part
                   buf aid seq pid allow-remote repair-p))))))))))

(defun nnus-article--apply-error (buf summary-buf aid err-msg)
  "Display ERR-MSG for AID in BUF linked to SUMMARY-BUF."
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (nnus-article-html-cleanup-buffer buf)
      (setf nnus-article--summary summary-buf
            nnus-article--aid aid
            (nnus-article-state-headers (nnus-article-doc)) nil
            (nnus-article-state-parts (nnus-article-doc)) nil
            (nnus-article-state-html-embeds (nnus-article-doc)) nil
            nnus-article--status
            (format "[Article %d unavailable: %s]" aid err-msg))
      (nnus-article-refresh buf nil)))
  (message "Article %d unavailable: %s" aid err-msg))

(defun nnus-article--resolve-display-options
    (buf same-aid headers wash prefer reset-wash keep-wash)
  "Resolve effective `(HEADERS WASH PREFER)' for BUF display.
Resets transient state on BUF when SAME-AID is nil or RESET-WASH is
non-nil (unless KEEP-WASH is non-nil)."
  (with-current-buffer buf
    (when (and (not keep-wash) (or reset-wash (not same-aid)))
      (nnus-article-reset-transient-state))
    (let ((def-hdr (if nnus-article-verbose-headers 'all 'standard)))
      (list
       (or headers
           (if (and (not keep-wash) (not same-aid))
               def-hdr
             (nnus-article-state-headers-mode (nnus-article-doc)))
           def-hdr)
       (or wash (nnus-article-state-wash (nnus-article-doc)))
       (or prefer (nnus-article-state-prefer (nnus-article-doc)))))))

(defun nnus-article--build-get-params
    (aid eff-headers raw quote-fold select view group charset
         eff-wash eff-prefer)
  "Build `article.get' RPC parameter plist for AID.
Uses EFF-HEADERS, RAW, QUOTE-FOLD, SELECT, VIEW, GROUP, CHARSET,
EFF-WASH, and EFF-PREFER."
  (let* ((eff-qf (if (null quote-fold)
                     nnus-article-fold-quotes
                   (not (eq quote-fold :false))))
         (wire-wash (nnus-article--wire-wash eff-wash))
         (params (list :article_id aid
                       :headers (pcase eff-headers
                                  ('all "all")
                                  ('none "none")
                                  (_ "standard"))
                       :raw (if raw t :false)
                       :quote_fold (if eff-qf t :false)
                       :select (if select t :false)
                       :fetch t)))
    (when view
      (setq params (plist-put params :view view)))
    (when group
      (setq params (plist-put params :group_id group)))
    (when (and (stringp charset) (not (string-empty-p charset)))
      (setq params (plist-put params :charset charset)))
    (when wire-wash
      (setq params (plist-put params :wash wire-wash)))
    (when eff-prefer
      (setq params (plist-put params :prefer eff-prefer)))
    params))

(defun nnus-article--fetch-async
    (buf summary-buf aid params seq subject eff-headers raw charset
         eff-wash eff-prefer preserve-pos on-ready)
  "Dispatch non-blocking `article.get' PARAMS for AID into BUF.
Records pending banner using SUBJECT and drops stale replies whose
sequence no longer equals SEQ.  Applies EFF-HEADERS, RAW, CHARSET,
EFF-WASH, EFF-PREFER, and PRESERVE-POS for SUMMARY-BUF, then invokes
ON-READY."
  (with-current-buffer buf
    (nnus-article-html-cleanup-buffer buf)
    (setf nnus-article--aid aid
          (nnus-article-state-headers (nnus-article-doc)) nil
          (nnus-article-state-parts (nnus-article-doc)) nil
          (nnus-article-state-html-embeds (nnus-article-doc)) nil
          nnus-article--status
          (format "[Fetching article %d%s...]"
                  aid
                  (if (and (stringp subject)
                           (not (string-empty-p subject)))
                      (format ": %s" subject)
                    "")))
    (nnus-article-refresh buf nil))
  (nnus-ipc-call-async
   "article.get" params
   (lambda (res blob)
     (run-hook-with-args 'nnus-article-selected-functions
                         summary-buf aid res)
     (when (and (buffer-live-p buf)
                (eql seq (nnus-article-state-request-seq
                          (nnus-article-doc buf))))
       (nnus-article--apply-result
        buf summary-buf aid res blob
        eff-headers raw charset
        eff-wash eff-prefer preserve-pos t)
       (when (functionp on-ready)
         (funcall on-ready buf))))
   (lambda (err-obj)
     (when (and (buffer-live-p buf)
                (eql seq (nnus-article-state-request-seq
                          (nnus-article-doc buf))))
       (nnus-article--apply-error
        buf summary-buf aid
        (or (plist-get err-obj :msg)
            (plist-get err-obj :code)
            "fetch failed")))))
  'pending)

;;;###autoload
(cl-defun nnus-article-display
    (summary-buf aid &key (select t) view group headers raw
                 charset quote-fold fetched-p sync subject on-ready
                 wash prefer reset-wash keep-wash preserve-pos)
  "Fetch and render article AID into `*nnus-article*' for SUMMARY-BUF.
SELECT marks the article read/seen in VIEW or GROUP (preserving
protected marks).  HEADERS is `standard', `all', or `none'; RAW
displays raw RFC 5322 source; CHARSET overrides MIME decoding; WASH
supplies declarative washing options; PREFER overrides alternative
MIME order; RESET-WASH clears per-article toggles while KEEP-WASH
preserves them; PRESERVE-POS retains buffer point.  When FETCHED-P
or SYNC is non-nil (or `nnus-ipc-remote-wait-policy' waits), use the
synchronous fast path; otherwise fetch asynchronously without
blocking Emacs.  Optional ON-READY runs with the article buffer once
rendering succeeds."
  (let* ((buf (nnus-article-ensure-buffer summary-buf))
         (same-aid (eql aid (with-current-buffer buf nnus-article--aid)))
         (opts (nnus-article--resolve-display-options
                buf same-aid headers wash prefer reset-wash keep-wash))
         (eff-headers (nth 0 opts))
         (eff-wash (nth 1 opts))
         (eff-prefer (nth 2 opts))
         (params (nnus-article--build-get-params
                  aid eff-headers raw quote-fold select view group
                  charset eff-wash eff-prefer))
         (seq (with-current-buffer buf
                (setf (nnus-article-state-request-seq (nnus-article-doc))
                      (1+ (nnus-article-state-request-seq
                           (nnus-article-doc))))))
         (do-sync (or sync
                      fetched-p
                      (and (fboundp 'nnus-ipc-should-wait-p)
                           (nnus-ipc-should-wait-p t nil)))))
    (if (not do-sync)
        (nnus-article--fetch-async
         buf summary-buf aid params seq subject eff-headers raw charset
         eff-wash eff-prefer preserve-pos on-ready)
      (condition-case err
          (let* ((reply (nnus-ipc-call "article.get" params))
                 (res (car reply))
                 (blob (cdr reply)))
            (nnus-article--apply-result
             buf summary-buf aid res blob
             eff-headers raw charset
             eff-wash eff-prefer preserve-pos)
            (when (functionp on-ready)
              (funcall on-ready buf))
            t)
        (nnus-ipc-rpc-error
         (nnus-article--apply-error
          buf summary-buf aid (or (nth 2 err) "RPC error"))
         nil)))))

(defun nnus-article-close ()
  "Close `*nnus-article*' and remove its dedicated role window."
  (let ((awin (nnus-window-find-role 'article))
        (abuf (get-buffer nnus-article-buffer-name)))
    (cond
     ((and (window-live-p awin)
           (> (length (window-list nil 'no-minibuf)) 1))
      (delete-window awin))
     ((window-live-p awin)
      (set-window-parameter awin 'nnus-role nil)))
    (when (buffer-live-p abuf)
      (nnus-article-html-cleanup-buffer abuf)
      (kill-buffer abuf))))

;;;; Resize, theme, and buffer-kill lifecycle hooks

(defun nnus-article--on-kill-buffer ()
  "Cancel resize timers and clean up embedded `xwidget's on kill."
  (let ((doc nnus-article--doc))
    (when (and doc (timerp (nnus-article-state-resize-timer doc)))
      (cancel-timer (nnus-article-state-resize-timer doc))
      (setf (nnus-article-state-resize-timer doc) nil)))
  (nnus-article-html-cleanup-buffer (current-buffer)))

(defun nnus-article--on-before-exit ()
  "Clean up embedded `xwidget' objects before exiting nnus."
  (when-let* ((buf (get-buffer nnus-article-buffer-name)))
    (nnus-article-html-cleanup-buffer buf)))

(defun nnus-article--on-theme-change (&rest _args)
  "Restyle mounted HTML `xwidget' objects when the Emacs theme changes."
  (when-let* ((buf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (nnus-article-html-restyle-buffer
         buf (nnus-article-state-html-paper-p (nnus-article-doc)))))))

(defun nnus-article--run-resize (buf)
  "Reflow BUF and resize mounted `xwidget' widgets after window resize."
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (let* ((doc (nnus-article-doc))
             (win (get-buffer-window buf t)))
        (setf (nnus-article-state-resize-timer doc) nil)
        (when (window-live-p win)
          (let ((w (window-body-width win)))
            (unless (eql w (nnus-article-state-last-width doc))
              (setf (nnus-article-state-last-width doc) w)
              (if (> (nnus-article-html-xwidget-count buf) 0)
                  (let* ((cw (frame-char-width))
                         (w-px (max 220 (- (window-body-width win t)
                                           (* 2 cw))))
                         (h-px
                          (max 140
                               (floor
                                (* (window-body-height win t)
                                   nnus-article-xwidget-max-height-ratio)))))
                    (nnus-article-html-resize-xwidgets buf w-px h-px))
                (nnus-article-refresh buf t)))))))))

(defun nnus-article--on-window-size-change (_frame)
  "Schedule debounced reflow when `*nnus-article*' window width changes."
  (when-let* ((buf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (let* ((doc (nnus-article-doc))
               (win (get-buffer-window buf t))
               (w (and (window-live-p win) (window-body-width win))))
          (when (and w (not (eql w (nnus-article-state-last-width doc))))
            (when (timerp (nnus-article-state-resize-timer doc))
              (cancel-timer (nnus-article-state-resize-timer doc)))
            (setf (nnus-article-state-resize-timer doc)
                  (run-with-idle-timer
                   0.12 nil #'nnus-article--run-resize buf))))))))

(add-hook 'nnus-before-exit-hook #'nnus-article--on-before-exit)
(when (boundp 'enable-theme-functions)
  (add-hook 'enable-theme-functions #'nnus-article--on-theme-change))

(defun nnus-article-view-setup-mode ()
  "Initialize buffer-local state and lifecycle hooks for Article mode."
  (buffer-disable-undo)
  (setq-local truncate-lines nnus-article-truncate-lines)
  (setq-local cursor-type 'bar)
  (nnus-render-activate-theme-sync)
  (when (functionp nnus-article-sync-header-line-handler)
    (funcall nnus-article-sync-header-line-handler))
  (setq-local nnus-article--doc
              (nnus-article-make-state
               :headers-mode (if nnus-article-verbose-headers
                                 'all
                               'standard)
               :emphasis-p nnus-article-emphasize
               :buttonize-body nnus-article-display-buttonized
               :header-attachments nnus-article-show-header-attachments
               :html-paper-p (eq nnus-article-html-dark-mode 'paper)))
  (add-hook 'kill-buffer-hook #'nnus-article--on-kill-buffer nil t)
  (add-hook 'window-size-change-functions
            #'nnus-article--on-window-size-change nil t))

(provide 'nnus-article-view)
;;; nnus-article-view.el ends here
