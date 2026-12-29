;;; nnus-article.el --- Block-widget Article view and delegation for nnus -*- lexical-binding: t; -*-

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

;; Daemon-backed Article reader buffer (`*nnus-article*') rendered via
;; top-level flat `yibie/textui' custom block widgets (never `:type
;; :text' on large bodies or diffs).  Prose, quotes, signatures, and
;; rendered HTML soft-wrap to window width inside `:textui-layout' via
;; `nnus-wrap-text'; unified diffs and code stay verbatim with
;; `truncate-lines' enabled.  Unbound keys delegate seamlessly to the
;; paired `*nnus-summary*' buffer while keeping article paging, button
;; navigation, digits, `C-u', `M-x', and `C-c' prefixes intact.

;;; Code:

(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'diff-mode)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(declare-function nnus-summary-next-page "nnus-summary"
                  (&optional lines circular stop))
(declare-function nnus-summary-prev-page "nnus-summary"
                  (&optional lines move))
(declare-function nnus-summary-expand-window "nnus-summary"
                  (&optional arg))
(declare-function nnus-summary-refer-article "nnus-summary"
                  (message-id))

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
  '("Subject" "From" "To" "Cc" "Newsgroups" "Date")
  "Ordered list of RFC 5322 header fields shown in standard mode.
Headers appear in this order when `nnus-article-verbose-headers' is
nil.  Using `nnus-summary-toggle-header' shows all headers."
  :type '(repeat string)
  :set #'nnus-article--set-visible-headers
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

(defvar nnus-article-buffer-name "*nnus-article*"
  "Name of the nnus Article buffer.")

(defvar nnus-article--url-regexp
  (concat
   "\\(\\(?:https?\\|ftp\\|news\\|nntp\\)://"
   "[^] \t\n\r<>\"'()[{}]+\\|"
   "mailto:[^] \t\n\r<>\"'()[{}]+\\)")
  "Regexp matching clickable URLs inside article prose.")

(defvar nnus-article--email-regexp
  "\\([[:alnum:]._%+-]+@[[:alnum:].-]+\\.[[:alpha:]]\\{2,\\}\\)"
  "Regexp matching email addresses buttonized in article headers.")

(defvar nnus-article--emphasis-regexp
  (concat
   "\\(?:\\`\\|[ \t\n(\\[\"']\\)"
   "\\("
   "\\*\\(?:[[:alnum:]][^*\n]*?[[:alnum:]]\\|[[:alnum:]]\\)\\*"
   "\\|"
   "/\\(?:[[:alnum:]][^/\n]*?[[:alnum:]]\\|[[:alnum:]]\\)/"
   "\\|"
   "_\\(?:[[:alnum:]][^_\n]*?[[:alnum:]]\\|[[:alnum:]]\\)_"
   "\\)"
   "\\(?:\\'\\|[ \t\n.,;:!?)\"']\\)")
  "Regexp matching `*bold*', `/italic/', and `_underline_' runs.")

(defvar nnus-article--own-keys
  '("SPC" "S-SPC" "DEL" "<delete>" "h" "s" "?" "<" ">"
    "TAB" "<backtab>" "RET" "<mouse-2>"
    "C-c ^" "C-c C-b" "C-c TAB" "C-h k" "C-h c" "C-h b")
  "Article buffer keys kept local and never delegated to Summary.")

;;;; Buffer-local Article state

(cl-defstruct (nnus-article-state
               (:constructor nnus-article--make-state)
               (:conc-name nnus-article--s-)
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
  (request-seq 0)
  (pending-header-spans nil)
  (wrap-scratch nil))

(defvar-local nnus-article--doc nil
  "Buffer-local `nnus-article-state' struct for `*nnus-article*'.")

(defsubst nnus-article--doc (&optional buffer)
  "Return `nnus-article-state' for BUFFER (creating it when nil)."
  (if buffer
      (with-current-buffer buffer
        (or nnus-article--doc
            (setq nnus-article--doc (nnus-article--make-state))))
    (or nnus-article--doc
        (setq nnus-article--doc (nnus-article--make-state)))))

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

;;;; Fast prose soft wrapping (no per-character layout properties)

(defun nnus-article--wrap-buffer ()
  "Return a reusable scratch buffer for `nnus-wrap-text'."
  (or (and (buffer-live-p (nnus-article--s-wrap-scratch (nnus-article--doc)))
           (nnus-article--s-wrap-scratch (nnus-article--doc)))
      (setf (nnus-article--s-wrap-scratch (nnus-article--doc))
            (let ((b (generate-new-buffer " *nnus-wrap*")))
              (with-current-buffer b
                (buffer-disable-undo))
              b))))

(defun nnus-wrap-text (text width &optional prefix)
  "Soft-wrap TEXT to WIDTH display columns using C column primitives.
Hard newlines are preserved; long lines break at the last blank
before WIDTH, or hard-break at WIDTH when no blank exists (for
example continuous CJK runs or long URLs).  Tabs are expanded first.
When PREFIX is a string, repeat it on continuation lines; when PREFIX
is `quote', preserve each line's own leading `>' citation prefix."
  (let ((col (max 16 (or width 72)))
        (buf (nnus-article--wrap-buffer)))
    (with-current-buffer buf
      (erase-buffer)
      (insert (or text ""))
      (untabify (point-min) (point-max))
      (goto-char (point-min))
      (while (not (eobp))
        (let* ((bol (point))
               (line-prefix
                (cond
                 ((eq prefix 'quote)
                  (if (looking-at "[ \t]*\\(?:>[ \t]*\\)+")
                      (let ((m (match-string 0)))
                        (if (< (string-width m) (- col 8))
                            m
                          ""))
                    ""))
                 ((stringp prefix) prefix)
                 (t "")))
               (plen (length line-prefix)))
          (while (progn (move-to-column col) (not (eolp)))
            (when (> (current-column) col)
              (backward-char))
            (when (<= (point) (+ bol plen))
              (goto-char (+ bol plen))
              (unless (eolp)
                (forward-char 1)))
            (let ((brk (point)))
              (skip-chars-backward "^ \t" (+ bol plen))
              (if (> (point) (+ bol plen))
                  (progn
                    (delete-horizontal-space)
                    (insert "\n"))
                (goto-char brk)
                (insert "\n"))
              (when (> plen 0)
                (insert line-prefix))
              (setq bol (line-beginning-position)))))
        (forward-line 1))
      (buffer-string))))

;;;; URL and toggle buttons

(defun nnus-article-copy-string ()
  "Copy the string or URL from the button at point to the kill ring."
  (interactive)
  (let* ((btn (button-at (point)))
         (val (and btn (or (button-get btn 'nnus-url)
                           (button-label btn)))))
    (unless (and (stringp val) (not (string-empty-p val)))
      (user-error "No button string at point"))
    (kill-new val)
    (message "Copied: %s" val)))

(defvar-keymap nnus-article-url-button-map
  :doc "Keymap active when point sits on a URL button in Article."
  :parent button-map
  "RET" #'push-button
  "<mouse-2>" #'push-button
  "u" #'nnus-article-copy-string)

(defun nnus-article--url-action (button)
  "Open the URL stored on BUTTON with `browse-url'."
  (let ((url (button-get button 'nnus-url)))
    (when (and (stringp url) (not (string-empty-p url)))
      (browse-url url))))

(define-button-type 'nnus-article-url
  'face 'nnus-article-url
  'follow-link t
  'keymap nnus-article-url-button-map
  'action #'nnus-article--url-action
  'help-echo "RET or mouse-2: browse URL; u: copy URL")

(defun nnus-article--fold-action (button)
  "Toggle collapsed state for the part referenced by BUTTON."
  (let ((part-id (button-get button 'nnus-part-id)))
    (when part-id
      (let ((part (seq-find (lambda (p)
                              (eql (plist-get p :id) part-id))
                            (nnus-article--s-parts (nnus-article--doc)))))
        (when part
          (plist-put part :collapsed
                     (not (plist-get part :collapsed)))
          (nnus-article-refresh (current-buffer) t))))))

(define-button-type 'nnus-article-fold
  'face 'nnus-article-fold
  'follow-link t
  'action #'nnus-article--fold-action
  'help-echo "RET or mouse-2: toggle folded block")

(defun nnus-article--trim-url-trailing (end)
  "Return adjusted URL end position before trailing punctuation at END."
  (save-excursion
    (goto-char end)
    (while (and (> (point) (line-beginning-position))
                (memq (char-before) '(?. ?, ?\; ?: ?! ??)))
      (backward-char 1))
    (point)))

(defun nnus-article--buttonize-urls (from to &optional make-buttons)
  "Collect URLs in buffer range FROM..TO and optionally buttonize.
When MAKE-BUTTONS is non-nil, wrap matches in `nnus-article-url'."
  (save-excursion
    (goto-char from)
    (while (re-search-forward nnus-article--url-regexp to t)
      (let* ((beg (match-beginning 1))
             (end (nnus-article--trim-url-trailing (match-end 1)))
             (url (buffer-substring-no-properties beg end)))
        (when (> end beg)
          (unless (member url (nnus-article--s-urls (nnus-article--doc)))
            (push url (nnus-article--s-urls (nnus-article--doc))))
          (when make-buttons
            (make-text-button beg end
                              :type 'nnus-article-url
                              'nnus-url url)))))))

(defun nnus-article--buttonize-emails (from to)
  "Turn bare email addresses in buffer range FROM..TO into buttons."
  (save-excursion
    (goto-char from)
    (while (re-search-forward nnus-article--email-regexp to t)
      (let* ((beg (match-beginning 1))
             (end (match-end 1))
             (addr (buffer-substring-no-properties beg end)))
        (when (and (> end beg)
                   (not (button-at beg))
                   (not (button-at (1- end))))
          (let ((url (concat "mailto:" addr)))
            (unless (member url (nnus-article--s-urls (nnus-article--doc)))
              (push url (nnus-article--s-urls (nnus-article--doc))))
            (make-text-button beg end
                              :type 'nnus-article-url
                              'nnus-url url)))))))

(defun nnus-article--apply-emphasis (from to)
  "Highlight `*bold*', `/italic/', and `_underline_' inside FROM..TO."
  (save-excursion
    (goto-char from)
    (while (re-search-forward nnus-article--emphasis-regexp to t)
      (let* ((beg (match-beginning 1))
             (end (match-end 1))
             (delim (char-after beg))
             (face (pcase delim
                     (?* 'nnus-article-emphasis-bold)
                     (?/ 'nnus-article-emphasis-italic)
                     (?_ 'nnus-article-emphasis-underline))))
        (when (and face (> end beg)
                   (not (button-at beg))
                   (not (button-at (1- end))))
          (add-face-text-property beg end face nil))
        (goto-char end)))))

(defun nnus-article--jump-part-action (button)
  "Jump point to the body part identified by header BUTTON."
  (let* ((pid (button-get button 'nnus-jump-part-id))
         (pos (and pid (text-property-any
                        (point-min) (point-max) 'nnus-part-id pid))))
    (if pos
        (goto-char pos)
      (message "Part #%s is not currently displayed" pid))))

(define-button-type 'nnus-article-part-jump
  'face 'nnus-article-attachment-pill
  'follow-link t
  'action #'nnus-article--jump-part-action
  'help-echo "RET or mouse-2: jump to MIME part")

(defun nnus-article-collect-urls ()
  "Return the ordered list of URLs collected from `*nnus-article*'."
  (let ((buf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (reverse (nnus-article--s-urls (nnus-article--doc)))))))

;;;; Top-level flat TextUI custom block widgets

(defun nnus-article--header-face-for (name)
  "Return the semantic value face for RFC 5322 header NAME."
  (pcase (downcase name)
    ("subject" 'nnus-article-header-subject)
    ("from" 'nnus-article-header-from)
    (_ 'nnus-article-header-value)))

(defun nnus-article--order-headers (headers)
  "Order and filter HEADERS according to `nnus-article-visible-headers'.
When `headers-mode' is `all' or `nnus-article-visible-headers' is nil,
return HEADERS unchanged."
  (let ((doc (nnus-article--doc)))
    (if (or (eq (nnus-article--s-headers-mode doc) 'all)
            (nnus-article--s-raw-mode doc)
            (null nnus-article-visible-headers))
        headers
      (let ((by-key (make-hash-table :test 'equal))
            (ordered nil))
        (dolist (pair headers)
          (let* ((name (if (vectorp pair) (aref pair 0) (car pair)))
                 (k (downcase (or name ""))))
            (puthash k (append (gethash k by-key) (list pair)) by-key)))
        (dolist (want nnus-article-visible-headers)
          (dolist (pair (gethash (downcase want) by-key))
            (push pair ordered)))
        (if ordered (nreverse ordered) headers)))))

(defun nnus-article--headers-layout (widget width)
  "Format RFC 5322 headers for WIDGET wrapped to WIDTH columns."
  (let* ((raw-headers (widget-get widget :headers))
         (headers (nnus-article--order-headers raw-headers))
         (status (widget-get widget :status))
         (col (max 24 (or width 72)))
         (style nnus-article-header-style)
         (chunks nil)
         (spans nil)
         (off 0))
    (setf (nnus-article--s-pending-header-spans (nnus-article--doc)) nil)
    (dolist (pair headers)
      (let* ((name (if (vectorp pair) (aref pair 0) (car pair)))
             (raw-val (if (vectorp pair) (aref pair 1) (cdr pair)))
             (val (if (and (nnus-article--s-date-user-p (nnus-article--doc))
                           (integerp (nnus-article--s-date-epoch (nnus-article--doc)))
                           (equal (downcase name) "date"))
                      (format-time-string
                       nnus-article-date-user-format
                       (seconds-to-time (nnus-article--s-date-epoch (nnus-article--doc))))
                    raw-val))
             (prefix (concat name ": "))
             (wrapped (nnus-wrap-text (concat prefix val) col "  "))
             (line (concat wrapped "\n"))
             (len (length line))
             (nlen (length prefix)))
        (push (list off (+ off nlen) (+ off len)
                    (nnus-article--header-face-for name))
              spans)
        (push line chunks)
        (setq off (+ off len))))
    (when (and (stringp status) (not (string-empty-p status)))
      (let ((sline (concat (nnus-wrap-text status col) "\n")))
        (push (list off off (+ off (length sline))
                    'nnus-article-notice)
              spans)
        (push sline chunks)
        (setq off (+ off (length sline)))))
    (when (> off 0)
      (if (memq style '(card compact))
          (let* ((rule-ch (if (eq (nnus-render-effective-glyph-style)
                                  'ascii)
                              ?- ?─))
                 (rule (concat (make-string (min col 72) rule-ch) "\n")))
            (push (list off off (+ off (length rule))
                        'nnus-surface-separator)
                  spans)
            (push rule chunks)
            (setq off (+ off (length rule))))
        (push "\n" chunks)
        (setq off (1+ off))))
    (setf (nnus-article--s-pending-header-spans (nnus-article--doc)) (nreverse spans))
    (apply #'concat (nreverse chunks))))

(defun nnus-article--headers-attach (widget from to)
  "Attach header block WIDGET to FROM..TO and apply semantic faces."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t)
        (card-p (eq nnus-article-header-style 'card)))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (sp (nnus-article--s-pending-header-spans (nnus-article--doc)))
      (let ((p0 (+ from (nth 0 sp)))
            (pn (+ from (nth 1 sp)))
            (p1 (+ from (nth 2 sp)))
            (vface (nth 3 sp)))
        (cond
         ((memq vface '(nnus-article-notice nnus-surface-separator))
          (put-text-property p0 p1 'face vface))
         (nnus-article--highlight-headers
          (when (< p0 pn)
            (put-text-property p0 pn 'face 'nnus-article-header-name))
          (when (< pn p1)
            (put-text-property pn p1 'face vface))
          (when card-p
            (add-face-text-property
             p0 p1 'nnus-article-header-card t)))
         (t
          (put-text-property p0 p1 'face 'default)))))
    (when (nnus-article--s-buttonize-headers (nnus-article--doc))
      (nnus-article--buttonize-urls from to t)
      (nnus-article--buttonize-emails from to))
    (setf (nnus-article--s-pending-header-spans (nnus-article--doc)) nil)))

(define-widget 'nnus-article-headers 'default
  "Top-level block widget rendering RFC 5322 article headers."
  :textui-layout #'nnus-article--headers-layout
  :textui-attach #'nnus-article--headers-attach)

(defun nnus-article--header-attachments-layout (widget _width)
  "Format clickable attachment summary pill buttons for WIDGET."
  (let ((atts (widget-get widget :attachments))
        (chunks (list "Attachments:"))
        (spans nil)
        (off (length "Attachments:")))
    (setf (nnus-article--s-pending-att-spans (nnus-article--doc)) nil)
    (dolist (part atts)
      (let* ((pid (or (plist-get part :id) 0))
             (name (or (plist-get part :name)
                       (plist-get part :mime)
                       "part"))
             (bytes (or (plist-get part :bytes) 0))
             (btn (format "[#%d %s (%s)]"
                          pid name (nnus-article--format-size bytes))))
        (push " " chunks)
        (setq off (1+ off))
        (push (list off (+ off (length btn)) pid) spans)
        (push btn chunks)
        (setq off (+ off (length btn)))))
    (push "\n\n" chunks)
    (setf (nnus-article--s-pending-att-spans (nnus-article--doc)) (nreverse spans))
    (apply #'concat (nreverse chunks))))

(defun nnus-article--header-attachments-attach (widget from to)
  "Attach header attachment summary WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (add-text-properties from to '(read-only t front-sticky t))
    (put-text-property from to 'face 'nnus-article-attachment)
    (dolist (sp (nnus-article--s-pending-att-spans (nnus-article--doc)))
      (let ((p0 (+ from (nth 0 sp)))
            (p1 (+ from (nth 1 sp)))
            (pid (nth 2 sp)))
        (when (< p0 p1)
          (make-text-button p0 p1
                            :type 'nnus-article-part-jump
                            'nnus-jump-part-id pid))))
    (setf (nnus-article--s-pending-att-spans (nnus-article--doc)) nil)))

(define-widget 'nnus-article-header-attachments 'default
  "Top-level block widget listing attachment jump buttons in header."
  :textui-layout #'nnus-article--header-attachments-layout
  :textui-attach #'nnus-article--header-attachments-attach)

(defun nnus-article--quote-face (depth)
  "Return the quote face corresponding to nesting DEPTH."
  (cond
   ((or (null depth) (<= depth 1)) 'nnus-article-quote-1)
   ((= depth 2) 'nnus-article-quote-2)
   (t 'nnus-article-quote-3)))

(defun nnus-article--part-face (kind depth)
  "Return the body face for decoded part KIND and quote DEPTH."
  (pcase kind
    ("quote" (if nnus-article--highlight-citation
                 (nnus-article--quote-face depth)
               'default))
    ("signature" (if nnus-article--highlight-signature
                     'nnus-article-signature
                   'default))
    ("html-text" (if nnus-article-proportional-fonts
                     'nnus-article-html-proportional
                   'default))
    ("code" 'nnus-article-code)
    ("notice" 'nnus-article-notice)
    ("attachment" 'nnus-article-attachment)
    (_ 'default)))

(defun nnus-article--fold-label (part)
  "Return the collapsed summary banner string for PART."
  (let ((kind (plist-get part :kind))
        (lines (or (plist-get part :lines) 0))
        (bytes (or (plist-get part :bytes) 0))
        (mime (or (plist-get part :mime) "text/plain")))
    (if (equal kind "quote")
        (format "[+%d quoted lines, RET to expand]\n" lines)
      (format "[+%d KiB %s (%d lines), RET to expand]\n"
              (max 1 (/ (+ bytes 1023) 1024)) mime lines))))

(defun nnus-article--prose-layout (widget width)
  "Soft-wrap prose, quote, or signature WIDGET to WIDTH columns."
  (let* ((part (widget-get widget :part))
         (kind (plist-get part :kind))
         (collapsed (plist-get part :collapsed))
         (collapsible (plist-get part :collapsible))
         (text (or (plist-get part :text) ""))
         (col (max 20 (1- (or width 72)))))
    (if collapsed
        (nnus-article--fold-label part)
      (let* ((prefix (if (equal kind "quote") 'quote nil))
             (wrapped (nnus-wrap-text text col prefix))
             (head (if (and collapsible
                            (nnus-article--s-buttonize-body (nnus-article--doc)))
                       "[- fold]\n"
                     "")))
        (concat head wrapped
                (if (string-suffix-p "\n" wrapped) "" "\n"))))))

(defun nnus-article--prose-attach (widget from to)
  "Attach prose block WIDGET to FROM..TO with faces and buttons."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (kind (plist-get part :kind))
         (depth (plist-get part :depth))
         (collapsed (plist-get part :collapsed))
         (collapsible (plist-get part :collapsible))
         (face (nnus-article--part-face kind depth)))
    (add-text-properties
     from to
     (list 'nnus-part-id pid 'read-only t 'front-sticky t))
    (if collapsed
        (let ((bend (max from (1- to))))
          (put-text-property from to 'face 'nnus-article-fold)
          (make-text-button from bend
                            :type 'nnus-article-fold
                            'nnus-part-id pid))
      (let ((body-from from))
        (when (and collapsible
                   (nnus-article--s-buttonize-body (nnus-article--doc))
                   (< (+ from 8) to))
          (make-text-button from (+ from 8)
                            :type 'nnus-article-fold
                            'nnus-part-id pid)
          (setq body-from (min to (+ from 9))))
        (when (< body-from to)
          (put-text-property body-from to 'face face)
          (nnus-article--buttonize-urls
           body-from to (nnus-article--s-buttonize-body (nnus-article--doc)))
          (when (nnus-article--s-emphasis-p (nnus-article--doc))
            (nnus-article--apply-emphasis body-from to)))))))

(define-widget 'nnus-article-prose 'default
  "Top-level block widget for soft-wrapped prose, quotes, and sigs."
  :textui-layout #'nnus-article--prose-layout
  :textui-attach #'nnus-article--prose-attach)

(defun nnus-article--paint-diff-lines (from to)
  "Highlight unified diff lines across FROM..TO within line budget."
  (save-excursion
    (goto-char from)
    (let ((count 0)
          (limit nnus-article-max-diff-fontify-lines))
      (while (and (< (point) to) (< count limit))
        (let* ((bol (point))
               (eol (min to (line-end-position)))
               (c (char-after bol))
               (face
                (cond
                 ((or (looking-at-p "diff --git ")
                      (looking-at-p "--- ")
                      (looking-at-p "\\+\\+\\+ "))
                  'diff-file-header)
                 ((looking-at-p "index ")
                  'diff-header)
                 ((looking-at-p "@@ ")
                  'diff-hunk-header)
                 ((eq c ?+) 'diff-added)
                 ((eq c ?-) 'diff-removed)
                 (t 'nnus-article-code))))
          (put-text-property bol eol 'face face))
        (setq count (1+ count))
        (forward-line 1))
      (when (< (point) to)
        (put-text-property (point) to 'face 'nnus-article-code)))))

(defun nnus-article--verbatim-layout (widget width)
  "Lay out verbatim diff, code, or raw WIDGET at column WIDTH.
Unwrapped diffs and code stay verbatim; wrapped blocks wrap at WIDTH."
  (let* ((part (widget-get widget :part))
         (collapsed (plist-get part :collapsed))
         (wrapped-p (plist-get part :code-wrapped))
         (text (or (plist-get part :text) "")))
    (cond
     (collapsed (nnus-article--fold-label part))
     (wrapped-p
      (let ((w (nnus-wrap-text text (max 20 (1- (or width 72)))
                               "↪ ")))
        (concat w (if (string-suffix-p "\n" w) "" "\n"))))
     (t
      (concat text (if (string-suffix-p "\n" text) "" "\n"))))))

(defun nnus-article--verbatim-attach (widget from to)
  "Attach diff, code, or raw block WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (kind (plist-get part :kind))
         (collapsed (plist-get part :collapsed)))
    (add-text-properties
     from to
     (list 'nnus-part-id pid 'read-only t 'front-sticky t))
    (cond
     (collapsed
      (let ((bend (max from (1- to))))
        (put-text-property from to 'face 'nnus-article-fold)
        (make-text-button from bend
                          :type 'nnus-article-fold
                          'nnus-part-id pid)))
     ((equal kind "diff")
      (nnus-article--paint-diff-lines from to))
     (t
      (put-text-property from to 'face 'nnus-article-code)))))

(define-widget 'nnus-article-verbatim 'default
  "Top-level block widget for raw diffs, code blocks, and raw source."
  :textui-layout #'nnus-article--verbatim-layout
  :textui-attach #'nnus-article--verbatim-attach)

(defun nnus-article--format-size (bytes)
  "Format integer BYTES as a concise human-readable byte string."
  (let ((n (max 0 (or bytes 0))))
    (cond
     ((>= n (* 1024 1024)) (format "%.1f MiB" (/ (float n) 1048576.0)))
     ((>= n 1024) (format "%.1f KiB" (/ (float n) 1024.0)))
     (t (format "%d B" n)))))

(defun nnus-article--mime-button-label (part)
  "Format the bracketed MIME button label string for PART."
  (let* ((pid (or (plist-get part :id) 0))
         (mime (or (plist-get part :mime) "application/octet-stream"))
         (name (plist-get part :name))
         (bytes (or (plist-get part :bytes) 0))
         (size-s (nnus-article--format-size bytes)))
    (if (and (stringp name) (not (string-empty-p name)))
        (format "[%d. %s; %s (%s)]" pid mime name size-s)
      (format "[%d. %s (%s)]" pid mime size-s))))

(defun nnus-article--mime-button-layout (widget width)
  "Lay out a clickable MIME part button WIDGET within WIDTH columns."
  (let* ((part (widget-get widget :part))
         (label (nnus-article--mime-button-label part)))
    (concat (nnus-wrap-text label (max 24 (1- (or width 72)))) "\n")))

(defun nnus-article--mime-button-attach (widget from to)
  "Attach MIME part button WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (bend (max from (1- to))))
    (add-text-properties
     from to
     (list 'nnus-part-id pid
           'nnus-mime-part part
           'read-only t
           'front-sticky t))
    (when (< from bend)
      (make-text-button from bend
                        :type 'nnus-article-mime-part
                        'nnus-part-id pid
                        'nnus-mime-part part))))

(define-widget 'nnus-article-mime-button 'default
  "Top-level block widget rendering a clickable MIME part button."
  :textui-layout #'nnus-article--mime-button-layout
  :textui-attach #'nnus-article--mime-button-attach)

(defun nnus-article--attachment-layout (widget width)
  "Format an attachment MIME button for WIDGET within WIDTH columns."
  (nnus-article--mime-button-layout widget width))

(defun nnus-article--attachment-attach (widget from to)
  "Attach attachment MIME button WIDGET to FROM..TO."
  (nnus-article--mime-button-attach widget from to))

(define-widget 'nnus-article-attachment 'default
  "Top-level block widget for MIME attachment buttons."
  :textui-layout #'nnus-article--attachment-layout
  :textui-attach #'nnus-article--attachment-attach)

(defun nnus-article--sep-layout (_widget _width)
  "Emit a single blank separator line between article blocks."
  "\n")

(defun nnus-article--sep-attach (widget from to)
  "Attach blank separator WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (add-text-properties from to '(read-only t front-sticky t))))

(define-widget 'nnus-article-sep 'default
  "Single blank separator line between top-level article blocks."
  :textui-layout #'nnus-article--sep-layout
  :textui-attach #'nnus-article--sep-attach)

;;;; Frame assembly and refresh

(defun nnus-article--image-rows (part)
  "Choose TextUI `:image' row height for image PART."
  (let ((h (plist-get part :h)))
    (if (and (integerp h) (> h 0))
        (max 4 (min nnus-article-image-max-rows
                    (ceiling (/ (float h) 16.0))))
      12)))

(defun nnus-article--part-widget (part)
  "Convert decoded PART plist into a top-level TextUI element."
  (let ((kind (plist-get part :kind))
        (file (plist-get part :file)))
    (cond
     ((and (equal kind "image")
           (stringp file)
           (file-readable-p file))
      (list :type :image
            :file file
            :rows (nnus-article--image-rows part)
            :alt (format "[Image #%d: %s]"
                         (or (plist-get part :id) 0)
                         (or (plist-get part :name)
                             (plist-get part :mime)
                             "image"))))
     ((or (equal kind "attachment") (equal kind "image"))
      (list :type 'nnus-article-attachment :part part))
     ((or (equal kind "diff")
          (equal kind "code")
          (equal kind "raw"))
      (list :type 'nnus-article-verbatim :part part))
     (t
      (list :type 'nnus-article-prose :part part)))))

(defun nnus-article--header-lookup (headers target)
  "Return the value of RFC 5322 header TARGET in HEADERS, or nil."
  (let ((want (downcase target))
        (found nil))
    (dolist (pair headers)
      (unless found
        (let ((name (if (vectorp pair) (aref pair 0) (car pair)))
              (val (if (vectorp pair) (aref pair 1) (cdr pair))))
          (when (and (stringp name) (equal (downcase name) want))
            (setq found val)))))
    found))

(defun nnus-article--render-header-line ()
  "Return the sticky four-zone `header-line-format' string for Article."
  (let* ((doc (nnus-article--doc))
         (headers (nnus-article--s-headers doc))
         (raw-p (nnus-article--s-raw-mode doc))
         (action (propertize (if raw-p "[Raw]" "[Article]")
                             'face 'nnus-header-line-action))
         (subj (nnus-article--header-lookup headers "subject"))
         (from (nnus-article--header-lookup headers "from"))
         (info (cond
                ((and (stringp subj) (not (string-empty-p subj))) subj)
                (nnus-article--aid (format "Article #%d" nnus-article--aid))
                (t "No article")))
         (extras nil)
         (mclass (nnus-article--s-mime-class doc))
         (bentry (and (> mclass 0) (nnus-render-mime-badge-entry mclass)))
         (epoch (nnus-article--s-date-epoch doc))
         (att-cnt (cl-count-if
                   (lambda (p) (equal (plist-get p :kind) "attachment"))
                   (nnus-article--s-parts doc)))
         (stats-parts nil))
    (when (and (stringp from) (not (string-empty-p from)))
      (push (nnus-render-format-author from 'name-or-address) extras))
    (when (and bentry (not (string-empty-p (car bentry))))
      (push (car bentry) extras))
    (when (nnus-article--s-charset doc)
      (push (nnus-article--s-charset doc) extras))
    (when (> att-cnt 0)
      (push (format "%d att" att-cnt) stats-parts))
    (when (and (integerp epoch) (> epoch 0))
      (push (nnus-render-format-date epoch 'smart) stats-parts))
    (nnus-render-header-line
     action info
     (when extras (mapconcat #'identity (nreverse extras) " · "))
     (when stats-parts
       (mapconcat #'identity (nreverse stats-parts) " · "))
     (window-body-width))))

(defun nnus-article--sync-header-line ()
  "Sync buffer-local `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-article--render-header-line)))))

(defun nnus-article--render (_state)
  "Render `*nnus-article*' as a flat top-level sequence of blocks."
  (nnus-article--sync-header-line)
  (setf (nnus-article--s-urls (nnus-article--doc)) nil)
  (let ((items nil))
    (when (or (nnus-article--s-headers (nnus-article--doc)) nnus-article--status)
      (push (list :type 'nnus-article-headers
                  :headers (nnus-article--s-headers (nnus-article--doc))
                  :status nnus-article--status)
            items))
    (unless nnus-article--status
      (when (nnus-article--s-header-attachments (nnus-article--doc))
        (let ((atts (seq-filter
                     (lambda (p)
                       (let ((k (plist-get p :kind)))
                         (or (equal k "attachment")
                             (and (nnus-article--s-show-images (nnus-article--doc))
                                  (equal k "image")))))
                     (nnus-article--s-parts (nnus-article--doc)))))
          (when atts
            (push (list :type 'nnus-article-header-attachments
                        :attachments atts)
                  items))))
      (let ((first t)
            (no-blank (eq (plist-get (nnus-article--s-wash (nnus-article--doc))
                                     :all_blank_lines)
                          t)))
        (dolist (part (nnus-article--s-parts (nnus-article--doc)))
          (unless (and (not (nnus-article--s-show-images (nnus-article--doc)))
                       (equal (plist-get part :kind) "image"))
            (unless first
              (let* ((txt (plist-get part :text))
                     (starts-blank
                      (and (not (plist-get part :collapsed))
                           (stringp txt)
                           (string-prefix-p "\n" txt))))
                (unless (or no-blank starts-blank)
                  (push (list :type 'nnus-article-sep) items))))
            (setq first nil)
            (let* ((pid (plist-get part :id))
                   (kind (plist-get part :kind))
                   (inlined (cdr (assq pid (nnus-article--s-inlined-parts (nnus-article--doc)))))
                   (is-att (or (equal kind "attachment")
                               (and (equal kind "image")
                                    (not (and (stringp
                                               (plist-get part :file))
                                              (file-readable-p
                                               (plist-get part
                                                          :file))))))))
              (when (and (nnus-article--s-mime-buttons-all (nnus-article--doc)) (not is-att))
                (push (list :type 'nnus-article-mime-button :part part)
                      items))
              (if (and inlined (not is-att))
                  (let* ((notice-p (plist-get inlined :notice-p))
                         (imime (or (plist-get inlined :mime)
                                    (plist-get part :mime)
                                    "text/plain"))
                         (ikind (cond
                                 (notice-p "notice")
                                 ((member imime
                                          '("text/x-diff"
                                            "text/x-patch"))
                                  "diff")
                                 (t "text")))
                         (ipart (list :id pid
                                      :kind ikind
                                      :mime imime
                                      :bytes (or (plist-get inlined
                                                            :bytes)
                                                 0)
                                      :text (or (plist-get inlined :text)
                                                ""))))
                    (push (nnus-article--part-widget ipart) items))
                (push (nnus-article--part-widget part) items)
                (when (and inlined is-att)
                  (let* ((notice-p (plist-get inlined :notice-p))
                         (imime (or (plist-get inlined :mime)
                                    (plist-get part :mime)
                                    "text/plain"))
                         (ikind (cond
                                 (notice-p "notice")
                                 ((member imime
                                          '("text/x-diff"
                                            "text/x-patch"))
                                  "diff")
                                 (t "text")))
                         (ipart (list :id pid
                                      :kind ikind
                                      :mime imime
                                      :bytes (or (plist-get inlined
                                                            :bytes)
                                                 0)
                                      :text (or (plist-get inlined :text)
                                                ""))))
                    (push (nnus-article--part-widget ipart) items)))))))))
    (or (nreverse items)
        (list (list :type 'nnus-article-headers
                    :headers nil
                    :status "(no article selected)")))))

(defun nnus-article-refresh (&optional buffer preserve-pos)
  "Refresh `*nnus-article*' BUFFER while keeping undo disabled.
When PRESERVE-POS is non-nil, keep buffer point and window start."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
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
        (nnus-article--s-headers-mode (nnus-article--doc buf))
      (if nnus-article-verbose-headers 'all 'standard))))

(defun nnus-article-set-buttonize-body (flag)
  "Update body buttonizing to FLAG in `*nnus-article*' and refresh."
  (when-let* ((abuf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p abuf)
      (with-current-buffer abuf
        (setf (nnus-article--s-buttonize-body (nnus-article--doc)) flag))
      (nnus-article-refresh abuf t))))

(defun nnus-article-enable-mime-buttons (&optional show-all-parts)
  "Enable clickable MIME buttons on all parts of the active article.
When SHOW-ALL-PARTS is non-nil, also expand all alternatives."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (need-rpc (or (not same-p) (and show-all-parts t))))
    (with-current-buffer abuf
      (setf (nnus-article--s-mime-buttons-all (nnus-article--doc)) t)
      (when show-all-parts
        (setf (nnus-article--s-wash (nnus-article--doc))
              (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                         :view_all_parts t))))
    (if need-rpc
        (nnus-article-redisplay-washed ctx t)
      (nnus-article-refresh abuf t))))

(defun nnus-article-repair-multipart ()
  "Request broken-multipart repair for the active article and redisplay."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setf (nnus-article--s-wash (nnus-article--doc))
            (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                       :repair_multipart t)))
    (nnus-article-redisplay-washed ctx t)))

;;;; Payload materialization from IPC reply + blob / stage files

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
             (name (plist-get wp :name))
             (depth (plist-get wp :depth))
             (fold (eq (plist-get wp :fold) t))
             (bytes (or (plist-get wp :bytes) 0))
             (lines (plist-get wp :lines))
             (w (plist-get wp :w))
             (h (plist-get wp :h))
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
                    :name name
                    :depth depth
                    :fold fold
                    :collapsible collapsible
                    :collapsed collapsed
                    :code-wrapped nil
                    :bytes bytes
                    :lines lines
                    :w w
                    :h h
                    :file file
                    :text text)
              out)))
    (nreverse out)))

(defun nnus-article--plist-delete (plist key)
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
         (setq w (plist-put w :deuglify_smartquotes t)))
        ('unfold-headers (setq w (plist-put w :unfold_headers t)))))
    w))

(defun nnus-article--reset-transient-state ()
  "Reset per-article washing and display toggles in current buffer."
  (let ((doc (nnus-article--doc)))
    (setf (nnus-article--s-wash doc) (nnus-article--default-wash-plist)
          (nnus-article--s-prefer doc) nil
          (nnus-article--s-date-user-p doc) nil
          (nnus-article--s-headers-mode doc)
          (if nnus-article-verbose-headers 'all 'standard)
          (nnus-article--s-raw-mode doc) nil
          (nnus-article--s-charset doc) nil
          nnus-article--highlight-headers t
          nnus-article--highlight-citation t
          nnus-article--highlight-signature t
          (nnus-article--s-emphasis-p doc)
          (or nnus-article-emphasize
              (memq 'emphasize nnus-article-default-wash))
          (nnus-article--s-buttonize-body doc)
          nnus-article-display-buttonized
          (nnus-article--s-buttonize-headers doc) nil
          (nnus-article--s-header-attachments doc)
          (and (memq 'header-attachments nnus-article-default-wash) t)
          (nnus-article--s-show-images doc) t
          (nnus-article--s-mime-buttons-all doc) nil
          (nnus-article--s-inlined-parts doc) nil)))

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

(defun nnus-article--ensure-buffer (summary-buf)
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
                  #'nnus-article-mode #'nnus-article--render nil)))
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
      (let ((hide-cit (and wash (plist-get wash :hide_citation))))
        (setf nnus-article--summary summary-buf
              nnus-article--aid aid
              (nnus-article--s-residency (nnus-article--doc)) (or (plist-get res :state) 2)
              (nnus-article--s-mime-class (nnus-article--doc))
              (or (plist-get res :mime_class) 0)
              (nnus-article--s-date-epoch (nnus-article--doc)) (plist-get res :date_epoch)
              (nnus-article--s-headers-mode (nnus-article--doc)) headers-mode
              (nnus-article--s-raw-mode (nnus-article--doc)) (and raw-mode t)
              (nnus-article--s-charset (nnus-article--doc)) charset
              (nnus-article--s-wash (nnus-article--doc)) wash
              (nnus-article--s-prefer (nnus-article--doc)) prefer
              (nnus-article--s-headers (nnus-article--doc))
              (append (or (plist-get res :headers) []) nil)
              (nnus-article--s-parts (nnus-article--doc))
              (nnus-article--decode-parts
               (or (plist-get res :parts) []) blob raw-mode hide-cit)
              nnus-article--status nil)
        (nnus-article-refresh buf preserve-pos)
        (run-hooks 'nnus-article-prepare-hook)
        (when nnus-ui-use-header-line
          (force-mode-line-update))))))

(defun nnus-article--apply-error (buf summary-buf aid err-msg)
  "Display ERR-MSG for AID in BUF linked to SUMMARY-BUF."
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (setf nnus-article--summary summary-buf
            nnus-article--aid aid
            (nnus-article--s-headers (nnus-article--doc)) nil
            (nnus-article--s-parts (nnus-article--doc)) nil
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
      (nnus-article--reset-transient-state))
    (let ((def-hdr (if nnus-article-verbose-headers 'all 'standard)))
      (list
       (or headers
           (if (and (not keep-wash) (not same-aid))
               def-hdr
             (nnus-article--s-headers-mode (nnus-article--doc)))
           def-hdr)
       (or wash (nnus-article--s-wash (nnus-article--doc)))
       (or prefer (nnus-article--s-prefer (nnus-article--doc)))))))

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
    (setf nnus-article--aid aid
          (nnus-article--s-headers (nnus-article--doc)) nil
          (nnus-article--s-parts (nnus-article--doc)) nil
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
                (eql seq (nnus-article--s-request-seq (nnus-article--doc buf))))
       (nnus-article--apply-result
        buf summary-buf aid res blob
        eff-headers raw charset
        eff-wash eff-prefer preserve-pos t)
       (when (functionp on-ready)
         (funcall on-ready buf))))
   (lambda (err-obj)
     (when (and (buffer-live-p buf)
                (eql seq (nnus-article--s-request-seq (nnus-article--doc buf))))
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
  (let* ((buf (nnus-article--ensure-buffer summary-buf))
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
                (setf (nnus-article--s-request-seq (nnus-article--doc))
                      (1+ (nnus-article--s-request-seq (nnus-article--doc))))))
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
      (kill-buffer abuf))))

;;;; Declarative article washing and display toggles

(defun nnus-article--summary-context (&optional sum-hint aid-hint)
  "Query `nnus-article-summary-context-function' with SUM-HINT, AID-HINT."
  (when (functionp nnus-article-summary-context-function)
    (funcall nnus-article-summary-context-function sum-hint aid-hint)))

(defun nnus-article--summary-buffer ()
  "Return the paired live Summary buffer, or nil."
  (or (and (buffer-live-p nnus-article--summary) nnus-article--summary)
      (plist-get (nnus-article--summary-context nnus-article--summary nil)
                 :summary)))

(defun nnus-article-wash-context ()
  "Return `(SUM ART-BUF AID SAME-P FETCHED-P VIEW GID)' for washing.
Signals `user-error' if no article is selected or under Summary point."
  (let* ((in-art (derived-mode-p 'nnus-article-mode))
         (existing (get-buffer nnus-article-buffer-name))
         (aid-hint (cond
                    (in-art nnus-article--aid)
                    ((and (not (derived-mode-p 'nnus-summary-mode))
                          (buffer-live-p existing))
                     (buffer-local-value 'nnus-article--aid existing))
                    (t nil)))
         (sum-hint (and in-art nnus-article--summary))
         (sctx (nnus-article--summary-context sum-hint aid-hint))
         (sum (or sum-hint (plist-get sctx :summary)))
         (aid (or aid-hint (plist-get sctx :aid)))
         (view (plist-get sctx :view))
         (gid (plist-get sctx :group)))
    (unless aid
      (user-error "No article selected"))
    (let* ((abuf (nnus-article--ensure-buffer sum))
           (same-p (and (eql aid (buffer-local-value
                                  'nnus-article--aid abuf))
                        (null (buffer-local-value
                               'nnus-article--status abuf))))
           (fetched-p
            (or (and same-p
                     (>= (nnus-article--s-residency (nnus-article--doc abuf))
                         2))
                (plist-get sctx :fetched-p))))
      (unless same-p
        (with-current-buffer abuf
          (nnus-article--reset-transient-state)))
      (list sum abuf aid same-p fetched-p view gid))))

(defun nnus-article-redisplay-washed (ctx &optional preserve-pos)
  "Redisplay the article described by CTX using current wash state.
When PRESERVE-POS is non-nil, keep `*nnus-article*' scroll position."
  (let* ((sum (nth 0 ctx))
         (abuf (nth 1 ctx))
         (aid (nth 2 ctx))
         (same-p (nth 3 ctx))
         (fetched-p (nth 4 ctx))
         (view (nth 5 ctx))
         (gid (nth 6 ctx))
         (hdrs (nnus-article--s-headers-mode (nnus-article--doc abuf)))
         (cs (nnus-article--s-charset (nnus-article--doc abuf)))
         (wash (nnus-article--s-wash (nnus-article--doc abuf)))
         (pref (nnus-article--s-prefer (nnus-article--doc abuf))))
    (nnus-article-display
     sum aid
     :select (not same-p)
     :view view
     :group gid
     :headers hdrs
     :raw nil
     :charset cs
     :wash wash
     :prefer pref
     :keep-wash t
     :preserve-pos (and same-p preserve-pos)
     :fetched-p fetched-p)))

(defun nnus-article--wash-bool-target (cur arg)
  "Compute desired boolean value from current CUR and prefix ARG."
  (cond
   ((null arg) (not cur))
   ((and (integerp arg) (<= arg 0)) nil)
   ((eq arg '-) nil)
   (t t)))

(defun nnus-article-toggle-wash-bool (key label &optional arg)
  "Toggle daemon wash boolean KEY, redisplay, and report LABEL.
Optional prefix ARG forces on (positive) or off (non-positive)."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (eq (plist-get (nnus-article--s-wash (nnus-article--doc)) key) t)))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setf (nnus-article--s-wash (nnus-article--doc))
              (if next
                  (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc))) key t)
                (nnus-article--plist-delete (nnus-article--s-wash (nnus-article--doc)) key)))))
    (nnus-article-redisplay-washed ctx t)
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article--set-wash-date (mode label)
  "Set daemon wash date format to MODE and report LABEL."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setf (nnus-article--s-date-user-p (nnus-article--doc)) nil
            (nnus-article--s-wash (nnus-article--doc))
            (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc))) :date mode)))
    (nnus-article-redisplay-washed ctx t)
    (message "Article date format: %s" label)))

(defun nnus-article--set-header-fold (mode label)
  "Set daemon wash header folding mode to MODE and report LABEL."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setf (nnus-article--s-wash (nnus-article--doc))
            (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                       :header_fold mode)))
    (nnus-article-redisplay-washed ctx t)
    (message "Article headers: %s" label)))

(defun nnus-article--toggle-hide-citation (mode label &optional arg)
  "Toggle citation hiding MODE (`all', `maybe', `followups') with ARG.
LABEL describes the active hiding scope."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (plist-get (nnus-article--s-wash (nnus-article--doc)) :hide_citation)))
        (setq next
              (cond
               ((and (integerp arg) (< arg 0)) "show")
               ((eq arg '-) "show")
               ((and arg (not (equal arg 0))) mode)
               ((equal cur mode) "show")
               (t mode)))
        (setf (nnus-article--s-wash (nnus-article--doc))
              (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                         :hide_citation next))))
    (nnus-article-redisplay-washed ctx t)
    (message "%s: %s" label (if (equal next "show") "shown" "hidden"))
    next))

(defun nnus-article--toggle-display-var (var-sym label &optional arg)
  "Toggle pure-display buffer-local VAR-SYM in `*nnus-article*'.
Reports LABEL and honors numeric prefix ARG without issuing an RPC
when the current article is already rendered."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next nil))
    (with-current-buffer abuf
      (setq next (nnus-article--wash-bool-target
                  (symbol-value var-sym) arg))
      (set var-sym next))
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article--toggle-doc-flag (slot label &optional arg)
  "Toggle pure-display `nnus-article-state' SLOT in `*nnus-article*'.
Reports LABEL and honors prefix ARG without an RPC when displayed."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next nil))
    (with-current-buffer abuf
      (let* ((st (nnus-article--doc))
             (cur (pcase slot
                    (:emphasis-p (nnus-article--s-emphasis-p st))
                    (:buttonize-body (nnus-article--s-buttonize-body st))
                    (:buttonize-headers
                     (nnus-article--s-buttonize-headers st))
                    (:header-attachments
                     (nnus-article--s-header-attachments st)))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (pcase slot
          (:emphasis-p (setf (nnus-article--s-emphasis-p st) next))
          (:buttonize-body
           (setf (nnus-article--s-buttonize-body st) next))
          (:buttonize-headers
           (setf (nnus-article--s-buttonize-headers st) next))
          (:header-attachments
           (setf (nnus-article--s-header-attachments st) next)))))
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article-apply-caesar (&optional arg)
  "Apply or toggle Caesar cipher rotation by ARG (default 13)."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (shift (if arg
                    (mod (prefix-numeric-value arg) 26)
                  13))
         (active nil))
    (with-current-buffer abuf
      (let ((cur (plist-get (nnus-article--s-wash (nnus-article--doc)) :caesar)))
        (cond
         ((or (= shift 0) (and (null arg) (eql cur 13)))
          (setf (nnus-article--s-wash (nnus-article--doc))
                (nnus-article--plist-delete
                 (nnus-article--s-wash (nnus-article--doc)) :caesar)
                active nil))
         (t
          (setf (nnus-article--s-wash (nnus-article--doc))
                (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                           :caesar shift)
                active shift)))))
    (nnus-article-redisplay-washed ctx t)
    (if active
        (message "Caesar rotation: +%d" active)
      (message "Caesar rotation: off"))
    active))

(defun nnus-article-apply-headers-mode (mode)
  "Switch `*nnus-article*' header visibility to MODE and redisplay."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setf (nnus-article--s-headers-mode (nnus-article--doc)) mode))
    (nnus-article-redisplay-washed ctx t)))

;; Whitespace & empty-line washing (`W E *`).

;;;###autoload
(defun nnus-article-remove-leading-whitespace (&optional arg)
  "Collapse excessive whitespace in article headers (`W E w').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :remove_header_whitespace "Header whitespace cleanup" arg))

;;;###autoload
(defun nnus-article-strip-trailing-space (&optional arg)
  "Strip trailing spaces from body lines (`W E e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :trailing_space "Strip trailing space" arg))

;;;###autoload
(defun nnus-article-strip-leading-space (&optional arg)
  "Strip leading spaces from body lines (`W E s').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :leading_space "Strip leading space" arg))

;;;###autoload
(defun nnus-article-strip-all-blank-lines (&optional arg)
  "Strip all blank lines from article prose (`W E A').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :all_blank_lines "Strip all blank lines" arg))

;;;###autoload
(defun nnus-article-strip-blank-lines (&optional arg)
  "Strip leading, trailing, and duplicate blank lines (`W E a').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :blank_lines "Strip blank lines" arg))

;;;###autoload
(defun nnus-article-strip-multiple-blank-lines (&optional arg)
  "Collapse consecutive blank lines into single blanks (`W E m').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :multiple_blank_lines "Collapse blank lines" arg))

;;;###autoload
(defun nnus-article-strip-leading-blank-lines (&optional arg)
  "Strip leading blank lines from article prose (`W E l').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :leading_blank "Strip leading blank lines" arg))

;;;###autoload
(defun nnus-article-remove-trailing-blank-lines (&optional arg)
  "Strip trailing blank lines from article prose (`W E t').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :trailing_blank "Strip trailing blank lines" arg))

;; Date formatting washing (`W T *`).

;;;###autoload
(defun nnus-article-date-user ()
  "Format the Date header using `nnus-article-date-user-format'."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx)))
    (with-current-buffer abuf
      (setf (nnus-article--s-date-user-p (nnus-article--doc)) t
            (nnus-article--s-wash (nnus-article--doc))
            (nnus-article--plist-delete (nnus-article--s-wash (nnus-article--doc)) :date)))
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "Article date format: user")))

;;;###autoload
(defun nnus-article-date-iso8601 ()
  "Format the Date header in compact ISO-8601 form (`W T i')."
  (interactive)
  (nnus-article--set-wash-date "iso" "ISO-8601"))

;;;###autoload
(defun nnus-article-date-original ()
  "Display the original raw Date header string (`W T o')."
  (interactive)
  (nnus-article--set-wash-date "orig" "original"))

;;;###autoload
(defun nnus-article-date-lapsed ()
  "Display the Date header as relative elapsed time (`W T e')."
  (interactive)
  (nnus-article--set-wash-date "lapsed" "lapsed"))

;;;###autoload
(defun nnus-article-date-english ()
  "Display the Date header in readable English prose (`W T p')."
  (interactive)
  (nnus-article--set-wash-date "english" "English"))

;;;###autoload
(defun nnus-article-date-local ()
  "Display the Date header converted to local time (`W T l')."
  (interactive)
  (nnus-article--set-wash-date "local" "local"))

;;;###autoload
(defun nnus-article-date-ut ()
  "Display the Date header converted to Universal Time (`W T u/z')."
  (interactive)
  (nnus-article--set-wash-date "ut" "UT"))

;; MIME washing (`W M *`).

;;;###autoload
(defun nnus-article-view-all-parts (&optional arg)
  "Toggle showing every branch of `multipart/alternative' (`W M v').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :view_all_parts "View all MIME alternatives" arg))

;;;###autoload
(defun nnus-article-buttonize-attachments-in-header (&optional arg)
  "Toggle clickable attachment buttons below headers (`W M h').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-doc-flag
   :header-attachments "Header attachment buttons" arg))

;;;###autoload
(defun nnus-article-decode-charset (&optional charset)
  "Redisplay the current article using explicit CHARSET (`W M c')."
  (interactive
   (list (nnus-mime-read-charset "Charset override: ")))
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (val (and (stringp charset) (string-trim charset))))
    (with-current-buffer abuf
      (setf (nnus-article--s-charset (nnus-article--doc))
            (if (and val (not (string-empty-p val))) val nil)))
    (nnus-article-redisplay-washed ctx t)
    (message "Article charset: %s"
             (or (nnus-article--s-charset (nnus-article--doc abuf))
                 "auto"))))

;;;###autoload
(defun nnus-article-decode-mime-words (&optional arg)
  "Toggle RFC 2047 MIME encoded-word decoding (`W M w').
With prefix ARG, positive enables decoding and non-positive shows
raw undecoded header words."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (not (eq (plist-get (nnus-article--s-wash (nnus-article--doc))
                                     :decode_mime_words)
                          :false))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setf (nnus-article--s-wash (nnus-article--doc))
              (if next
                  (nnus-article--plist-delete
                   (nnus-article--s-wash (nnus-article--doc)) :decode_mime_words)
                (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                           :decode_mime_words :false)))))
    (nnus-article-redisplay-washed ctx t)
    (message "MIME word decoding: %s" (if next "on" "off"))
    next))

;; Display & image washing (`W D *`).

;;;###autoload
(defun nnus-article-toggle-fonts (&optional arg)
  "Toggle proportional fonts for rendered HTML prose (`W D F').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next (nnus-article--wash-bool-target
                nnus-article-proportional-fonts arg)))
    (setq nnus-article-proportional-fonts next)
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "HTML proportional fonts: %s" (if next "on" "off"))
    next))

;;;###autoload
(defun nnus-article-show-images ()
  "Show inline images in `*nnus-article*' (`W D W')."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (need-fetch nil))
    (with-current-buffer abuf
      (setf need-fetch
            (and (eq (plist-get (nnus-article--s-wash (nnus-article--doc)) :remove_images) t)
                 (not (seq-some
                       (lambda (p)
                         (equal (plist-get p :kind) "image"))
                       (nnus-article--s-parts (nnus-article--doc)))))
            (nnus-article--s-show-images (nnus-article--doc)) t
            (nnus-article--s-wash (nnus-article--doc))
            (nnus-article--plist-delete
             (nnus-article--s-wash (nnus-article--doc)) :remove_images)))
    (if (and same-p (not need-fetch))
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx t))
    (message "Article inline images: shown")))

;;;###autoload
(defun nnus-article-remove-images ()
  "Remove inline images from `*nnus-article*' (`W D D')."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx)))
    (with-current-buffer abuf
      (setf (nnus-article--s-show-images (nnus-article--doc)) nil
            (nnus-article--s-wash (nnus-article--doc))
            (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                       :remove_images t)))
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "Article inline images: hidden")))

;;;###autoload
(defun nnus-article-emojize-symbols (&optional arg)
  "Toggle emoji presentation on supported Unicode symbols (`W D e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :emojize "Emoji presentation" arg))

;; Header folding (`W G *`).

;;;###autoload
(defun nnus-article-fold-newsgroups ()
  "Fold Newsgroups and Followup-To headers (`W G n')."
  (interactive)
  (nnus-article--set-header-fold "fold_newsgroups" "folded newsgroups"))

;;;###autoload
(defun nnus-article-unfold-headers ()
  "Unfold multi-line RFC 5322 headers into single lines (`W G u')."
  (interactive)
  (nnus-article--set-header-fold "unfold" "unfolded"))

;;;###autoload
(defun nnus-article-fold-headers ()
  "Fold long RFC 5322 headers across continuation lines (`W G f')."
  (interactive)
  (nnus-article--set-header-fold "fold" "folded"))

;; Highlight toggles (`W H *`, pure display zero-RPC).

;;;###autoload
(defun nnus-article-highlight-signature (&optional arg)
  "Toggle signature block highlighting (`W H s').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--highlight-signature "Signature highlight" arg))

;;;###autoload
(defun nnus-article-highlight-citation (&optional arg)
  "Toggle cited passage highlighting (`W H c').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--highlight-citation "Citation highlight" arg))

;;;###autoload
(defun nnus-article-highlight-headers (&optional arg)
  "Toggle RFC 5322 header highlighting (`W H h').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--highlight-headers "Header highlight" arg))

;;;###autoload
(defun nnus-article-highlight (&optional arg)
  "Toggle header, citation, and signature highlighting (`W H a').
With prefix ARG, positive enables all and non-positive disables all."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((all-on (and nnus-article--highlight-headers
                         nnus-article--highlight-citation
                         nnus-article--highlight-signature)))
        (setq next (nnus-article--wash-bool-target all-on arg)
              nnus-article--highlight-headers next
              nnus-article--highlight-citation next
              nnus-article--highlight-signature next)))
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "Article highlighting: %s" (if next "on" "off"))
    next))

;; Hiding washes (`W W *`).

;;;###autoload
(defun nnus-article-hide-citation (&optional arg)
  "Toggle collapsing all cited passages (`W W c').
With positive ARG, fold all quotes; with negative ARG, expand them."
  (interactive "P")
  (nnus-article--toggle-hide-citation "all" "Cited text" arg))

;;;###autoload
(defun nnus-article-hide-citation-maybe (&optional arg)
  "Toggle collapsing attributed cited passages.
With positive ARG, fold attributed quotes; negative expands them."
  (interactive "P")
  (nnus-article--toggle-hide-citation
   "maybe" "Attributed cited text" arg))

;;;###autoload
(defun nnus-article-hide-citation-in-followups (&optional arg)
  "Toggle collapsing citations in followup articles (`W W C').
With positive ARG, fold followup quotes; negative expands them."
  (interactive "P")
  (nnus-article--toggle-hide-citation
   "followups" "Followup cited text" arg))

;;;###autoload
(defun nnus-article-hide-signature (&optional arg)
  "Toggle hiding article signature blocks (`W W s').
With prefix ARG, positive hides and non-positive restores."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :signature_hide "Hide signature" arg))

;;;###autoload
(defun nnus-article-hide-pem (&optional arg)
  "Toggle hiding inline PEM and OpenPGP armor blocks (`W W P').
With prefix ARG, positive hides and non-positive restores."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :hide_pem "Hide PEM/PGP armor" arg))

;;;###autoload
(defun nnus-article-strip-banner (&optional arg)
  "Toggle stripping mailing-list footer banners (`W W B').
With prefix ARG, positive strips and non-positive restores."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :strip_banner "Strip banner" arg))

;;;###autoload
(defun nnus-article-hide-list-identifiers (&optional arg)
  "Toggle hiding mailing-list `[tag]' prefixes in Subject (`W W l').
With prefix ARG, positive hides and non-positive restores."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :hide_list_identifiers "Hide list identifiers" arg))

;;;###autoload
(defun nnus-article-hide-boring-headers (&optional arg)
  "Hide boring headers by switching to standard header mode (`W W b').
With negative prefix ARG, show all RFC 5322 headers instead."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next (if (or (eq arg '-) (and (integerp arg) (< arg 0)))
                   'all
                 'standard)))
    (with-current-buffer abuf
      (setf (nnus-article--s-headers-mode (nnus-article--doc)) next))
    (nnus-article-redisplay-washed ctx t)
    (message "Article headers: %s" next)))

;;;###autoload
(defun nnus-article-hide-headers (&optional arg)
  "Hide unwanted headers (`all' -> `standard') or toggle all headers.
When currently displaying full headers, switch back to standard
headers; when already showing standard headers, hide all headers; when
hidden, restore them.  With negative ARG, restore headers."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (setf next
            (cond
             ((or (eq arg '-) (and (integerp arg) (< arg 0)))
              (if nnus-article-verbose-headers 'all 'standard))
             ((and (consp arg) (>= (car arg) 16)) 'none)
             ((eq (nnus-article--s-headers-mode (nnus-article--doc)) 'all) 'standard)
             ((eq (nnus-article--s-headers-mode (nnus-article--doc)) 'none)
              (if nnus-article-verbose-headers 'all 'standard))
             (t 'none))
            (nnus-article--s-headers-mode (nnus-article--doc)) next))
    (nnus-article-redisplay-washed ctx t)
    (message "Article headers: %s" next)))

;;;###autoload
(defun nnus-article-hide (&optional arg)
  "Toggle hiding gruft (headers, quotes, sig, PEM, banners) (`W W a').
With positive ARG, hide all gruft; with negative ARG, restore."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (hide-p nil))
    (with-current-buffer abuf
      (let ((active
             (and (eq (plist-get (nnus-article--s-wash (nnus-article--doc)) :signature_hide) t)
                  (eq (plist-get (nnus-article--s-wash (nnus-article--doc)) :hide_pem) t)
                  (eq (plist-get (nnus-article--s-wash (nnus-article--doc)) :strip_banner) t))))
        (setq hide-p (nnus-article--wash-bool-target active arg))
        (if hide-p
            (let ((w (copy-sequence (nnus-article--s-wash (nnus-article--doc)))))
              (setf w (plist-put w :hide_citation "all")
                    w (plist-put w :signature_hide t)
                    w (plist-put w :hide_pem t)
                    w (plist-put w :strip_banner t)
                    w (plist-put w :hide_list_identifiers t)
                    (nnus-article--s-wash (nnus-article--doc)) w
                    (nnus-article--s-headers-mode (nnus-article--doc)) 'standard))
          (let ((w (nnus-article--s-wash (nnus-article--doc))))
            (dolist (k '(:signature_hide :hide_pem :strip_banner
                                         :hide_list_identifiers))
              (setq w (nnus-article--plist-delete w k)))
            (setf w (plist-put (copy-sequence w)
                               :hide_citation "show")
                  (nnus-article--s-wash (nnus-article--doc)) w
                  (nnus-article--s-headers-mode (nnus-article--doc))
                  (if nnus-article-verbose-headers 'all 'standard))))))
    (nnus-article-redisplay-washed ctx t)
    (message "Hide article gruft: %s" (if hide-p "on" "off"))
    hide-p))

;; Outlook deuglification (`W Y *`).

;;;###autoload
(defun nnus-article-outlook-deuglify (&optional arg)
  "Toggle full Outlook deuglification (unwrap, attrib, cite) (`W Y f').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (and (eq (plist-get (nnus-article--s-wash (nnus-article--doc))
                                     :outlook_unwrap)
                          t)
                      (eq (plist-get (nnus-article--s-wash (nnus-article--doc))
                                     :outlook_attribution)
                          t)
                      (eq (plist-get (nnus-article--s-wash (nnus-article--doc))
                                     :outlook_citation)
                          t))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (if next
            (let ((w (copy-sequence (nnus-article--s-wash (nnus-article--doc)))))
              (setf w (plist-put w :outlook_unwrap t)
                    w (plist-put w :outlook_attribution t)
                    w (plist-put w :outlook_citation t)
                    (nnus-article--s-wash (nnus-article--doc)) w))
          (let ((w (nnus-article--s-wash (nnus-article--doc))))
            (dolist (k '(:outlook_unwrap :outlook_attribution
                                         :outlook_citation))
              (setq w (nnus-article--plist-delete w k)))
            (setf (nnus-article--s-wash (nnus-article--doc)) w)))))
    (nnus-article-redisplay-washed ctx t)
    (message "Outlook deuglify: %s" (if next "on" "off"))
    next))

;;;###autoload
(defun nnus-article-outlook-rearrange-citation (&optional arg)
  "Toggle Outlook top-posted citation rearrangement (`W Y c').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :outlook_citation "Outlook rearrange citation" arg))

;;;###autoload
(defun nnus-article-outlook-repair-attribution (&optional arg)
  "Toggle Outlook attribution repair (`W Y a').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :outlook_attribution "Outlook repair attribution" arg))

;;;###autoload
(defun nnus-article-outlook-unwrap-lines (&optional arg)
  "Toggle unwrapping broken Outlook citation lines (`W Y u').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :outlook_unwrap "Outlook unwrap citation lines" arg))

;; Single-key article washing commands (`W <x>`).

;;;###autoload
(defun nnus-article-wash-html (&optional arg)
  "Toggle between rendered HTML text and raw HTML source (`W h').
With positive ARG, show raw HTML source; with non-positive ARG, show
rendered HTML."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let* ((cur (eq (plist-get (nnus-article--s-wash (nnus-article--doc)) :html_source) t))
             (has-html-part
              (seq-some (lambda (p)
                          (equal (plist-get p :mime) "text/html"))
                        (nnus-article--s-parts (nnus-article--doc)))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setf (nnus-article--s-wash (nnus-article--doc))
              (if next
                  (plist-put (copy-sequence (nnus-article--s-wash (nnus-article--doc)))
                             :html_source t)
                (nnus-article--plist-delete
                 (nnus-article--s-wash (nnus-article--doc)) :html_source)))
        (cond
         ((and next (not has-html-part))
          (setf (nnus-article--s-prefer (nnus-article--doc)) ["text/html" "text/plain"]))
         ((not next)
          (setf (nnus-article--s-prefer (nnus-article--doc)) nil)))))
    (nnus-article-redisplay-washed ctx t)
    (message "HTML view: %s" (if next "raw source" "rendered"))
    next))

;;;###autoload
(defun nnus-article-treat-non-ascii (&optional arg)
  "Toggle transliterating non-ASCII Unicode characters (`W U').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :non_ascii "Non-ASCII transliteration" arg))

;;;###autoload
(defun nnus-article-treat-smartquotes (&optional arg)
  "Toggle replacing smartquotes and C1 punctuation (`W d').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :smartquotes "Smartquotes translation" arg))

;;;###autoload
(defun nnus-article-strip-headers-in-body (&optional arg)
  "Toggle stripping embedded header blocks from body (`W a').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :strip_headers_in_body "Strip body headers" arg))

;;;###autoload
(defun nnus-article-treat-ansi-sequences (&optional arg)
  "Toggle stripping ANSI terminal escape sequences (`W A').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :ansi "Strip ANSI escapes" arg))

;;;###autoload
(defun nnus-article-decode-hz (&optional arg)
  "Toggle HZ-GB-2312 (`~{...~}') decoding (`W Z').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :hz "HZ-GB-2312 decode" arg))

;;;###autoload
(defun nnus-article-de-base64-unreadable (&optional arg)
  "Toggle decoding raw Base64 blocks in body text (`W 6').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :base64 "Base64 body decode" arg))

;;;###autoload
(defun nnus-article-de-quoted-unreadable (&optional arg)
  "Toggle decoding raw Quoted-Printable runs in body text (`W q').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :qp "Quoted-Printable body decode" arg))

;;;###autoload
(defun nnus-article-remove-cr (&optional arg)
  "Toggle removing stray carriage-return characters (`W c').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :cr "Remove carriage returns" arg))

;;;###autoload
(defun nnus-article-capitalize-sentences (&optional arg)
  "Toggle capitalizing sentence-initial words (`W C').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :capitalize "Capitalize sentences" arg))

;;;###autoload
(defun nnus-article-toggle-truncate-lines (&optional arg)
  "Toggle `truncate-lines' inside `*nnus-article*' (`W L').
With prefix ARG, positive enables truncation and non-positive wraps."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (setq next (nnus-article--wash-bool-target truncate-lines arg)
            truncate-lines next))
    (message "Article truncate-lines: %s" (if next "on" "off"))
    next))

;;;###autoload
(defun nnus-article-fill-long-lines (&optional arg)
  "Toggle wrapping long body lines exceeding `fill-column' (`W Q').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :fill_long_lines "Fill long lines" arg))

;;;###autoload
(defun nnus-article-fill-cited-article (&optional arg)
  "Toggle refilling cited and prose paragraphs (`W w').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :fill_cited "Fill cited article" arg))

;;;###autoload
(defun nnus-article-emphasize (&optional arg)
  "Toggle `*bold*', `/italic/', and `_underline_' emphasis (`W e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-doc-flag
   :emphasis-p "Article emphasis" arg))

;;;###autoload
(defun nnus-article-treat-overstrike (&optional arg)
  "Toggle resolving backspace overstrike sequences (`W o').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :overstrike "Overstrike cleanup" arg))

;;;###autoload
(defun nnus-article-add-buttons-to-head (&optional arg)
  "Toggle clickable URL and email buttons in article headers (`W B').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-doc-flag
   :buttonize-headers "Header buttons" arg))

;;;###autoload
(defun nnus-article-add-buttons (&optional arg)
  "Toggle clickable URL and fold buttons in article body (`W b').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-doc-flag
   :buttonize-body "Article buttons" arg))

;;;; MIME backend registration for `nnus-mime'

(defun nnus-article--mime-context (&optional part-num ensure-loaded)
  "Resolve article and optional MIME PART-NUM context for `nnus-mime'.
When ENSURE-LOADED is non-nil and the selected article is not yet
rendered in `*nnus-article*', fetch it synchronously first.  When
PART-NUM is `:none', omit part resolution."
  (let* ((ctx (nnus-article-wash-context))
         (sum (nth 0 ctx))
         (abuf (nth 1 ctx))
         (aid (nth 2 ctx))
         (same-p (nth 3 ctx))
         (fetched-p (nth 4 ctx))
         (view (nth 5 ctx))
         (gid (nth 6 ctx)))
    (when (and ensure-loaded (not same-p))
      (nnus-article-display
       sum aid
       :select nil
       :view view
       :group gid
       :fetched-p fetched-p
       :sync t))
    (with-current-buffer abuf
      (let* ((parts (nnus-article--s-parts (nnus-article--doc)))
             (part nil))
        (unless (eq part-num :none)
          (let ((pid (cond
                      ((integerp part-num) part-num)
                      ((get-text-property (point) 'nnus-part-id))
                      (parts (plist-get (car parts) :id))
                      (t nil))))
            (setq part
                  (and pid
                       (seq-find
                        (lambda (p) (eql (plist-get p :id) pid))
                        parts)))
            (unless part
              (user-error "No such MIME part: %s" (or pid "none")))))
        (list :summary sum
              :article abuf
              :aid aid
              :view view
              :group gid
              :wash (nnus-article--s-wash (nnus-article--doc))
              :prefer (nnus-article--s-prefer (nnus-article--doc))
              :parts parts
              :part part)))))

(defun nnus-article--mime-inlined-p (abuf pid)
  "Return non-nil when MIME part PID is currently inlined in ABUF."
  (with-current-buffer abuf
    (assq pid (nnus-article--s-inlined-parts (nnus-article--doc)))))

(defun nnus-article--mime-set-inlined (abuf pid entry)
  "Update inlined MIME part PID in ABUF to ENTRY (or remove if nil)."
  (with-current-buffer abuf
    (setf (nnus-article--s-inlined-parts (nnus-article--doc))
          (if entry
              (cons (cons pid entry)
                    (assq-delete-all pid (nnus-article--s-inlined-parts (nnus-article--doc))))
            (assq-delete-all pid (nnus-article--s-inlined-parts (nnus-article--doc))))))
  (nnus-article-refresh abuf t))

(defun nnus-article--mime-toggle-collapsed (abuf part)
  "Toggle `:collapsed' state of MIME PART in ABUF and refresh."
  (let ((next (not (plist-get part :collapsed))))
    (with-current-buffer abuf
      (plist-put part :collapsed next))
    (nnus-article-refresh abuf t)
    next))

(setq nnus-mime-article-backend
      (list :context #'nnus-article--mime-context
            :inlined-p #'nnus-article--mime-inlined-p
            :set-inlined #'nnus-article--mime-set-inlined
            :toggle-collapsed #'nnus-article--mime-toggle-collapsed))

;;;; Article-buffer paging, wrapping, focus, and help commands

(defun nnus-article-goto-next-page (&optional lines)
  "Scroll forward one page (or LINES lines) in `*nnus-article*'.
At the end of the article, delegate to `nnus-summary-next-page' so
`SPC' advances to the next unread article."
  (interactive "P")
  (let ((sum nnus-article--summary))
    (if (pos-visible-in-window-p (point-max))
        (if (buffer-live-p sum)
            (let ((swin (get-buffer-window sum t)))
              (if (window-live-p swin)
                  (with-selected-window swin
                    (with-current-buffer sum
                      (nnus-summary-next-page lines)))
                (with-current-buffer sum
                  (nnus-summary-next-page lines))))
          (message "End of article"))
      (if lines
          (scroll-up (prefix-numeric-value lines))
        (scroll-up-command)))))

(defun nnus-article-goto-prev-page (&optional lines)
  "Scroll backward one page (or LINES lines) in `*nnus-article*'."
  (interactive "P")
  (if (pos-visible-in-window-p (point-min))
      (message "Beginning of article")
    (if lines
        (scroll-down (prefix-numeric-value lines))
      (scroll-down-command))))

(defun nnus-article-toggle-wrap-code ()
  "Toggle line wrapping for the verbatim code or diff block at point."
  (interactive)
  (let ((pid (get-text-property (point) 'nnus-part-id)))
    (unless pid
      (user-error "No article block at point"))
    (let ((part (seq-find (lambda (p) (eql (plist-get p :id) pid))
                          (nnus-article--s-parts (nnus-article--doc)))))
      (unless (and part (member (plist-get part :kind)
                                '("diff" "code" "raw")))
        (user-error "Current block is not a diff or code block"))
      (plist-put part :code-wrapped
                 (not (plist-get part :code-wrapped)))
      (nnus-article-refresh (current-buffer) t))))

(defun nnus-article--wrapped-message-id-at-point ()
  "Extract a `<id@host>' reference hard-wrapped across adjacent lines."
  (save-excursion
    (let* ((pt (point))
           (lim-beg (save-excursion (forward-line -2)
                                    (line-beginning-position)))
           (lim-end (save-excursion (forward-line 2)
                                    (line-end-position)))
           (open-pos (save-excursion
                       (when (search-backward "<" lim-beg t)
                         (point))))
           (close-pos (and open-pos
                           (save-excursion
                             (goto-char open-pos)
                             (when (search-forward ">" lim-end t)
                               (point))))))
      (when (and open-pos close-pos
                 (<= open-pos pt) (<= pt close-pos))
        (let* ((raw (buffer-substring-no-properties open-pos close-pos))
               (joined (replace-regexp-in-string "\r?\n" "" raw)))
          (when (string-match-p
                 "\\`<[^ \t\n\r<>@]+@[^ \t\n\r<>@]+>\\'" joined)
            joined))))))

(defun nnus-article--message-id-at-point ()
  "Extract a `<id@host>' or `news:id@host' reference on the current line."
  (let* ((bol (line-beginning-position))
         (eol (line-end-position))
         (pt (point))
         (rx (concat
              "\\(?:<\\([^ \t\n\r<>@]+@[^ \t\n\r<>@]+\\)>\\|"
              "\\b[Nn][Ee][Ww][Ss]:"
              "\\([^ \t\n\r<>@]+@[^ \t\n\r<>@]+\\)\\)"))
         (best nil)
         (best-dist most-positive-fixnum))
    (save-excursion
      (goto-char bol)
      (while (re-search-forward rx eol t)
        (let* ((mbeg (match-beginning 0))
               (mend (match-end 0))
               (m1 (match-string-no-properties 1))
               (m2 (match-string-no-properties 2))
               (id (or m1
                       (and m2
                            (string-trim-right m2 "[.,;:!?)\"']+"))))
               (dist (cond
                      ((and (<= mbeg pt) (<= pt mend)) 0)
                      ((>= mbeg pt) (- mbeg pt))
                      (t (+ 100000 (- pt mend))))))
          (when (and id (< dist best-dist))
            (setq best (concat "<" id ">")
                  best-dist dist)))))
    (or best (nnus-article--wrapped-message-id-at-point))))

;;;###autoload
(defun nnus-article-refer-article ()
  "Fetch the article whose Message-ID appears around point (`C-c ^')."
  (interactive)
  (let ((mid (nnus-article--message-id-at-point))
        (sum (nnus-article--summary-buffer)))
    (unless mid
      (user-error "No references around point"))
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (with-current-buffer sum
      (nnus-summary-refer-article mid))))

(defun nnus-article-show-summary ()
  "Select the paired `*nnus-summary*' window from `*nnus-article*'."
  (interactive)
  (let ((sum (nnus-article--summary-buffer)))
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (let ((win (or (get-buffer-window sum t)
                   (nnus-window-display-in-role sum nil))))
      (select-window win))))

(defun nnus-article-describe-briefly ()
  "Display a brief overview of `*nnus-article*' commands."
  (interactive)
  (message "%s"
           (concat
            "SPC/DEL page, </> top/bottom, TAB/S-TAB buttons, "
            "RET open, u copy URL, h/s summary, other keys -> Summary")))

;;;; Article -> Summary key delegation (Emacs 29+ keymap API)

(defun nnus-article-read-summary-keys (&optional _arg)
  "Read a Summary key sequence and run it in `*nnus-summary*'.
Pushes `last-command-event' back to the front of
`unread-command-events', reads the complete key sequence vector with
the Summary buffer active, preserves `current-prefix-arg', executes
the command in the Summary window, and returns focus to the Article
window when it remains live."
  (interactive "P")
  (let ((sum nnus-article--summary)
        (art-buf (current-buffer))
        (art-win (selected-window))
        keys func)
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (with-current-buffer sum
      (push last-command-event unread-command-events)
      (setq keys (read-key-sequence-vector nil t)
            func (keymap-lookup nil (key-description keys) t)))
    (if (or (null func) (eq func 'undefined) (numberp func))
        (user-error "%s is undefined" (key-description keys))
      (let ((swin (get-buffer-window sum t)))
        (if (window-live-p swin)
            (progn
              (select-window swin)
              (with-current-buffer sum
                (call-interactively func)))
          (with-current-buffer sum
            (call-interactively func))))
      (when (and (not (eq func #'nnus-summary-expand-window))
                 (window-live-p art-win)
                 (buffer-live-p art-buf)
                 (eq (window-buffer art-win) art-buf))
        (select-window art-win)))))

(defun nnus-article--resolve-key-help (keys)
  "Return `(SCOPE DESC . CMD)' for key vector KEYS in Article.
SCOPE is `article', `summary', or `global'.  When KEYS hits a
delegated Summary prefix, continue reading inside `*nnus-summary*'."
  (let* ((desc (key-description keys))
         (local-cmd (keymap-lookup (current-local-map) desc t))
         (global-cmd (keymap-lookup nil desc t)))
    (cond
     ((eq local-cmd #'nnus-article-read-summary-keys)
      (if (buffer-live-p nnus-article--summary)
          (with-current-buffer nnus-article--summary
            (let ((scmd (keymap-lookup nil desc t)))
              (if (keymapp scmd)
                  (progn
                    (setq unread-command-events
                          (append (listify-key-sequence keys)
                                  unread-command-events))
                    (let* ((full (read-key-sequence-vector nil t))
                           (fdesc (key-description full))
                           (fcmd (keymap-lookup nil fdesc t)))
                      (list 'summary fdesc fcmd)))
                (list 'summary desc scmd))))
        (list 'article desc local-cmd)))
     (local-cmd (list 'article desc local-cmd))
     (t (list 'global desc global-cmd)))))

(defun nnus-article-describe-key-briefly (&optional insert)
  "Describe the command bound to a key sequence in `*nnus-article*'.
Resolves delegated Summary keys to their actual Summary command.
With prefix argument INSERT, insert the message into the buffer."
  (interactive "P")
  (let* ((keys (read-key-sequence-vector "Describe key briefly: " t))
         (info (nnus-article--resolve-key-help keys))
         (scope (nth 0 info))
         (desc (nth 1 info))
         (cmd (nth 2 info))
         (text
          (cond
           ((or (null cmd) (eq cmd 'undefined))
            (format "%s is undefined" desc))
           ((eq scope 'summary)
            (format "%s delegates to Summary command `%s'" desc cmd))
           (t (format "%s runs the command `%s'" desc cmd)))))
    (if insert
        (insert text)
      (message "%s" text))))

(defun nnus-article-describe-key ()
  "Display full documentation for a key sequence in `*nnus-article*'.
Resolves delegated keys to the underlying `*nnus-summary*' command."
  (interactive)
  (let* ((keys (read-key-sequence-vector "Describe key: " t))
         (info (nnus-article--resolve-key-help keys))
         (desc (nth 1 info))
         (cmd (nth 2 info)))
    (if (and (symbolp cmd) (fboundp cmd) (not (eq cmd 'undefined)))
        (describe-function cmd)
      (message "%s is undefined" desc))))

(defun nnus-article-describe-bindings (&optional prefix)
  "Show all keybindings active in `*nnus-article*' for PREFIX."
  (interactive "P")
  (describe-bindings (and prefix (read-key-sequence-vector
                                  "Describe bindings for prefix: "))))

(defun nnus-article--on-kill ()
  "Clean up reusable wrap scratch buffer when `*nnus-article*' dies."
  (when (buffer-live-p (nnus-article--s-wrap-scratch (nnus-article--doc)))
    (kill-buffer (nnus-article--s-wrap-scratch (nnus-article--doc))))
  (setf (nnus-article--s-wrap-scratch (nnus-article--doc)) nil))

;;;; Keymap and major mode

(defvar-keymap nnus-article-mode-map
  :doc "Keymap for `nnus-article-mode' with Summary key delegation."
  :parent textui-mode-map
  ;; Article own keys (never delegated).
  "SPC" #'nnus-article-goto-next-page
  "S-SPC" #'nnus-article-goto-prev-page
  "DEL" #'nnus-article-goto-prev-page
  "<delete>" #'nnus-article-goto-prev-page
  "<" #'beginning-of-buffer
  ">" #'end-of-buffer
  "h" #'nnus-article-show-summary
  "s" #'nnus-article-show-summary
  "?" #'nnus-article-describe-briefly
  "C-h k" #'nnus-article-describe-key
  "C-h c" #'nnus-article-describe-key-briefly
  "C-h b" #'nnus-article-describe-bindings
  "C-c ^" #'nnus-article-refer-article
  "C-c C-b" #'nnus-bug
  "C-c TAB" #'nnus-info-find-node
  ;; Digits and negative argument stay local for prefix counts.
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
  ;; Native button navigation.
  "TAB" #'forward-button
  "<backtab>" #'backward-button
  "RET" #'push-button
  "<mouse-2>" #'push-button
  ;; Explicit Gnus-aligned delegated Summary keys.
  "C-d" #'nnus-article-read-summary-keys
  "e" #'nnus-article-read-summary-keys
  "M-g" #'nnus-article-read-summary-keys
  "M-^" #'nnus-article-read-summary-keys
  "M-#" #'nnus-article-read-summary-keys
  "M-*" #'nnus-article-read-summary-keys
  "M-u" #'nnus-article-read-summary-keys
  "<remap> <self-insert-command>" #'nnus-article-read-summary-keys)

(defun nnus-article-install-delegation (&optional summary-map)
  "Install Summary first-event delegation into `nnus-article-mode-map'.
Scans SUMMARY-MAP (defaulting to `nnus-summary-mode-map' when bound)
via `map-keymap-internal' (parents excluded), skipping Article own
keys, digits, `-', `remap', mouse/touch events, and `C-c'/`C-x'/`C-h'.
Expands `ESC' into individual Meta keys so global `M-x' and `M-:'
remain reachable while overriding inherited `special-mode-map' keys."
  (let ((smap (or summary-map
                  (and (boundp 'nnus-summary-mode-map)
                       nnus-summary-mode-map))))
    (when (and (keymapp smap) (boundp 'nnus-article-mode-map))
      (let ((own (mapcar (lambda (k) (aref (key-parse k) 0))
                         nnus-article--own-keys))
            (skip (list ?\C-c ?\C-x ?\C-h 'remap 'follow-link)))
        (map-keymap-internal
         (lambda (ev def)
           (cond
            ((or (memq ev own)
                 (memq ev skip)
                 (consp ev)
                 (and (integerp ev) (<= ?0 ev ?9))
                 (eq ev ?-)
                 (and (symbolp ev)
                      (string-match-p
                       "mouse\\|touch\\|wheel" (symbol-name ev)))))
            ((and (eq ev ?\e) (keymapp def))
             (map-keymap-internal
              (lambda (sub _d)
                (when (integerp sub)
                  (let ((mkey (key-description
                               (vector (logior sub (ash 1 27))))))
                    (when (and (key-valid-p mkey)
                               (not (member mkey
                                            nnus-article--own-keys)))
                      (keymap-set nnus-article-mode-map mkey
                                  #'nnus-article-read-summary-keys)))))
              def))
            (t
             (let ((kdesc (key-description (vector ev))))
               (when (and (key-valid-p kdesc)
                          (not (member kdesc nnus-article--own-keys)))
                 (keymap-set nnus-article-mode-map kdesc
                             #'nnus-article-read-summary-keys))))))
         smap)
        (keymap-set nnus-article-mode-map
                    "<remap> <self-insert-command>"
                    #'nnus-article-read-summary-keys)))))

(nnus-article-install-delegation)

;;;###autoload
(define-derived-mode nnus-article-mode textui-mode "nnus-Art"
  "Major mode for reading articles in `*nnus-article*'."
  (buffer-disable-undo)
  (setq-local truncate-lines nnus-article-truncate-lines)
  (setq-local cursor-type 'bar)
  (nnus-render-activate-theme-sync)
  (nnus-article--sync-header-line)
  (setq-local nnus-article--doc
              (nnus-article--make-state
               :headers-mode (if nnus-article-verbose-headers
                                 'all
                               'standard)
               :emphasis-p nnus-article-emphasize
               :buttonize-body nnus-article-display-buttonized))
  (add-hook 'kill-buffer-hook #'nnus-article--on-kill nil t))

(provide 'nnus-article)
;;; nnus-article.el ends here
