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
(require 'mailcap)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-summary)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(declare-function nnus-bug "nnus-group" ())
(declare-function nnus-info-find-node "nnus-group" ())
(declare-function nnus-summary-next-page "nnus-summary"
                  (&optional lines circular stop))
(declare-function nnus-summary-prev-page "nnus-summary"
                  (&optional lines move))
(declare-function nnus-summary-expand-window "nnus-summary"
                  (&optional arg))
(declare-function nnus-summary-refer-article "nnus-summary"
                  (message-id))
(declare-function nnus-summary--apply-article-selection
                  "nnus-summary" (aid res))
(declare-function nnus-summary--apply-local-mflags
                  "nnus-summary" (aids fn))
(declare-function nnus-summary--repaint-header-in-place
                  "nnus-summary" ())
(defvar nnus-summary--mflag-saved)

(defcustom nnus-article-display-buttonized t
  "When non-nil, highlight URLs and fold toggles as clickable buttons."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-article-fold-quotes t
  "When non-nil, initially fold long contiguous quoted passages."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-article-max-inline-bytes (* 1024 1024)
  "Byte threshold above which text or diff parts start folded."
  :type 'integer
  :group 'nnus)

(defcustom nnus-article-max-diff-fontify-lines 2000
  "Maximum lines of a diff part highlighted synchronously."
  :type 'integer
  :group 'nnus)

(defcustom nnus-article-image-max-rows 20
  "Maximum text rows allocated to an inline image part."
  :type 'integer
  :group 'nnus)

(defcustom nnus-article-truncate-lines t
  "Keep `truncate-lines' enabled in `*nnus-article*' for raw diffs."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-article-date-user-format "%a, %b %d %Y %T %Z"
  "Time format string used by `nnus-article-date-user' (`W T s')."
  :type 'string
  :group 'nnus)

(defcustom nnus-article-verbose-headers nil
  "When non-nil, permanently display all RFC 5322 headers (`W v')."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-article-emphasize nil
  "When non-nil, highlight `*bold*', `/italic/', and `_underline_'."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-article-proportional-fonts nil
  "When non-nil, use proportional fonts for rendered HTML prose."
  :type 'boolean
  :group 'nnus)

(defcustom nnus-article-save-directory nil
  "Default directory when saving articles or MIME parts.
When nil, default to the current `default-directory'."
  :type '(choice (const :tag "Current directory" nil)
                 directory)
  :group 'nnus)

(defcustom nnus-mime-external-viewer nil
  "Optional external viewer command for MIME parts (`K e').
When nil, look up `mailcap-mime-info' and fall back to `xdg-open'."
  :type '(choice (const :tag "Auto-detect viewer" nil)
                 string)
  :group 'nnus)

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

(defvar-local nnus-article--summary nil
  "Paired `*nnus-summary*' buffer for this article buffer.")

(defvar-local nnus-article--aid nil
  "Global article ID (`aid') currently displayed, or nil.")

(defvar-local nnus-article--state 0
  "Storage residency state of the displayed article.")

(defvar-local nnus-article--headers-mode 'standard
  "Active header visibility mode (`standard', `all', or `none').")

(defvar-local nnus-article--raw-mode nil
  "Non-nil when displaying raw RFC 5322 source.")

(defvar-local nnus-article--charset nil
  "Explicit charset override string for the current display, or nil.")

(defvar-local nnus-article--wash nil
  "Declarative daemon washing options plist for the current article.")

(defvar-local nnus-article--prefer nil
  "Optional MIME preference vector overriding `article.get' defaults.")

(defvar-local nnus-article--date-epoch nil
  "Parsed Unix timestamp of the article Date header, or nil.")

(defvar-local nnus-article--date-user-p nil
  "Non-nil when `nnus-article-date-user' (`W T s') formats Date.")

(defvar-local nnus-article--mime-class 0
  "Bitmask describing MIME content classes of the current article.")

(defvar-local nnus-article--highlight-headers t
  "Non-nil when RFC 5322 headers receive semantic faces (`W H h').")

(defvar-local nnus-article--highlight-citation t
  "Non-nil when cited blocks receive quote faces (`W H c').")

(defvar-local nnus-article--highlight-signature t
  "Non-nil when signature blocks receive signature face (`W H s').")

(defvar-local nnus-article--emphasis-p nil
  "Non-nil when `*bold*', `/italic/', `_underline_' are highlighted.")

(defvar-local nnus-article--buttonize-body t
  "Non-nil when body URLs and fold toggles are clickable (`W b').")

(defvar-local nnus-article--buttonize-headers nil
  "Non-nil when header URLs and addresses are clickable (`W B').")

(defvar-local nnus-article--header-attachments nil
  "Non-nil when attachment buttons appear below headers (`W M h').")

(defvar-local nnus-article--show-images t
  "Non-nil when inline image parts are rendered (`W D W'/`W D D').")

(defvar-local nnus-article--mime-buttons-all nil
  "Non-nil when every MIME part shows a clickable button (`K b').")

(defvar-local nnus-article--inlined-parts nil
  "Alist mapping part IDs to on-demand inlined payload plists.")

(defvar-local nnus-article--pending-att-spans nil
  "Header attachment button spans from layout to attach.")

(defvar-local nnus-article--headers nil
  "List of `[NAME VALUE]' header vectors for the current article.")

(defvar-local nnus-article--parts nil
  "List of decoded part plists for the current article.")

(defvar-local nnus-article--urls nil
  "Ordered list of unique URLs collected from the displayed article.")

(defvar-local nnus-article--status nil
  "Optional status or error banner shown instead of article parts.")

(defvar-local nnus-article--request-seq 0
  "Monotonic request counter discarding stale async article replies.")

(defvar-local nnus-article--pending-header-spans nil
  "Header span metadata passed from `:textui-layout' to `:textui-attach'.")

(defvar-local nnus-article--wrap-scratch nil
  "Reusable temporary buffer for fast `nnus-wrap-text' passes.")

;;;; Fast prose soft wrapping (no per-character layout properties)

(defun nnus-article--wrap-buffer ()
  "Return a reusable scratch buffer for `nnus-wrap-text'."
  (or (and (buffer-live-p nnus-article--wrap-scratch)
           nnus-article--wrap-scratch)
      (setq nnus-article--wrap-scratch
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
                            nnus-article--parts)))
        (when part
          (plist-put part :collapsed
                     (not (plist-get part :collapsed)))
          (nnus-article--refresh-buffer (current-buffer) t))))))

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
          (unless (member url nnus-article--urls)
            (push url nnus-article--urls))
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
            (unless (member url nnus-article--urls)
              (push url nnus-article--urls))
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
  'face 'nnus-article-fold
  'follow-link t
  'action #'nnus-article--jump-part-action
  'help-echo "RET or mouse-2: jump to MIME part")

(defvar-keymap nnus-article-mime-button-map
  :doc "Keymap active when point sits on a MIME part button."
  "RET" #'nnus-article-press-button
  "<mouse-2>" #'nnus-article-push-button
  "<down-mouse-3>" #'nnus-mime-button-menu
  "." #'nnus-mime-action-on-part
  "|" #'nnus-mime-pipe-part
  "e" #'nnus-mime-view-part-externally
  "E" #'nnus-mime-view-part-internally
  "i" #'nnus-mime-inline-part
  "c" #'nnus-mime-copy-part
  "C-o" #'nnus-mime-save-part-and-strip
  "o" #'nnus-mime-save-part
  "C" #'nnus-mime-view-part-as-charset
  "t" #'nnus-mime-view-part-as-type
  "v" #'nnus-mime-view-part)

(define-button-type 'nnus-article-mime-part
  'face 'nnus-article-mime-button
  'follow-link t
  'keymap nnus-article-mime-button-map
  'action #'nnus-article--mime-button-action
  'help-echo
  (concat "RET: toggle; o: save; i: inline; c: copy; "
          "|: pipe; e: external; .: act"))

(defun nnus-article-collect-urls ()
  "Return the ordered list of URLs collected from `*nnus-article*'."
  (let ((buf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (reverse nnus-article--urls)))))

;;;; Top-level flat TextUI custom block widgets

(defun nnus-article--header-face-for (name)
  "Return the semantic value face for RFC 5322 header NAME."
  (pcase (downcase name)
    ("subject" 'nnus-article-header-subject)
    ("from" 'nnus-article-header-from)
    (_ 'nnus-article-header-value)))

(defun nnus-article--headers-layout (widget width)
  "Format RFC 5322 headers for WIDGET wrapped to WIDTH columns."
  (let* ((headers (widget-get widget :headers))
         (status (widget-get widget :status))
         (col (max 24 (or width 72)))
         (chunks nil)
         (spans nil)
         (off 0))
    (setq nnus-article--pending-header-spans nil)
    (dolist (pair headers)
      (let* ((name (if (vectorp pair) (aref pair 0) (car pair)))
             (raw-val (if (vectorp pair) (aref pair 1) (cdr pair)))
             (val (if (and nnus-article--date-user-p
                           (integerp nnus-article--date-epoch)
                           (equal (downcase name) "date"))
                      (format-time-string
                       nnus-article-date-user-format
                       (seconds-to-time nnus-article--date-epoch))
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
      (let ((sep "\n"))
        (push sep chunks)
        (setq off (+ off (length sep)))))
    (setq nnus-article--pending-header-spans (nreverse spans))
    (apply #'concat (nreverse chunks))))

(defun nnus-article--headers-attach (widget from to)
  "Attach header block WIDGET to FROM..TO and apply semantic faces."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (sp nnus-article--pending-header-spans)
      (let ((p0 (+ from (nth 0 sp)))
            (pn (+ from (nth 1 sp)))
            (p1 (+ from (nth 2 sp)))
            (vface (nth 3 sp)))
        (cond
         ((eq vface 'nnus-article-notice)
          (put-text-property p0 p1 'face vface))
         (nnus-article--highlight-headers
          (when (< p0 pn)
            (put-text-property p0 pn 'face 'nnus-article-header-name))
          (when (< pn p1)
            (put-text-property pn p1 'face vface)))
         (t
          (put-text-property p0 p1 'face 'default)))))
    (when nnus-article--buttonize-headers
      (nnus-article--buttonize-urls from to t)
      (nnus-article--buttonize-emails from to))
    (setq nnus-article--pending-header-spans nil)))

(define-widget 'nnus-article-headers 'default
  "Top-level block widget rendering RFC 5322 article headers."
  :textui-layout #'nnus-article--headers-layout
  :textui-attach #'nnus-article--headers-attach)

(defun nnus-article--header-attachments-layout (widget _width)
  "Format clickable attachment summary buttons for WIDGET."
  (let ((atts (widget-get widget :attachments))
        (chunks (list "Attachments:"))
        (spans nil)
        (off (length "Attachments:")))
    (setq nnus-article--pending-att-spans nil)
    (dolist (part atts)
      (let* ((pid (or (plist-get part :id) 0))
             (name (or (plist-get part :name)
                       (plist-get part :mime)
                       "part"))
             (bytes (or (plist-get part :bytes) 0))
             (btn (format "[#%d %s (%d B)]" pid name bytes)))
        (push " " chunks)
        (setq off (1+ off))
        (push (list off (+ off (length btn)) pid) spans)
        (push btn chunks)
        (setq off (+ off (length btn)))))
    (push "\n\n" chunks)
    (setq nnus-article--pending-att-spans (nreverse spans))
    (apply #'concat (nreverse chunks))))

(defun nnus-article--header-attachments-attach (widget from to)
  "Attach header attachment summary WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (add-text-properties from to '(read-only t front-sticky t))
    (put-text-property from to 'face 'nnus-article-attachment)
    (dolist (sp nnus-article--pending-att-spans)
      (let ((p0 (+ from (nth 0 sp)))
            (p1 (+ from (nth 1 sp)))
            (pid (nth 2 sp)))
        (when (< p0 p1)
          (make-text-button p0 p1
                            :type 'nnus-article-part-jump
                            'nnus-jump-part-id pid))))
    (setq nnus-article--pending-att-spans nil)))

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
                            nnus-article--buttonize-body)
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
                   nnus-article--buttonize-body
                   (< (+ from 8) to))
          (make-text-button from (+ from 8)
                            :type 'nnus-article-fold
                            'nnus-part-id pid)
          (setq body-from (min to (+ from 9))))
        (when (< body-from to)
          (put-text-property body-from to 'face face)
          (nnus-article--buttonize-urls
           body-from to nnus-article--buttonize-body)
          (when nnus-article--emphasis-p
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

(defun nnus-article--render (_state)
  "Render `*nnus-article*' as a flat top-level sequence of blocks."
  (setq nnus-article--urls nil)
  (let ((items nil))
    (when (or nnus-article--headers nnus-article--status)
      (push (list :type 'nnus-article-headers
                  :headers nnus-article--headers
                  :status nnus-article--status)
            items))
    (unless nnus-article--status
      (when nnus-article--header-attachments
        (let ((atts (seq-filter
                     (lambda (p)
                       (let ((k (plist-get p :kind)))
                         (or (equal k "attachment")
                             (and nnus-article--show-images
                                  (equal k "image")))))
                     nnus-article--parts)))
          (when atts
            (push (list :type 'nnus-article-header-attachments
                        :attachments atts)
                  items))))
      (let ((first t)
            (no-blank (eq (plist-get nnus-article--wash
                                     :all_blank_lines)
                          t)))
        (dolist (part nnus-article--parts)
          (unless (and (not nnus-article--show-images)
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
                   (inlined (cdr (assq pid nnus-article--inlined-parts)))
                   (is-att (or (equal kind "attachment")
                               (and (equal kind "image")
                                    (not (and (stringp
                                               (plist-get part :file))
                                              (file-readable-p
                                               (plist-get part
                                                          :file))))))))
              (when (and nnus-article--mime-buttons-all (not is-att))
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

(defun nnus-article--refresh-buffer (&optional buffer preserve-pos)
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
             (collapsible (or (and (equal kind "quote") fold)
                              oversized))
             (collapsed (or (and (equal kind "quote")
                                 fold
                                 (or force-hide
                                     nnus-article-fold-quotes))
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

(defun nnus-article--reset-transient-state ()
  "Reset per-article washing and display toggles in current buffer."
  (setq nnus-article--wash nil
        nnus-article--prefer nil
        nnus-article--date-user-p nil
        nnus-article--headers-mode
        (if nnus-article-verbose-headers 'all 'standard)
        nnus-article--raw-mode nil
        nnus-article--charset nil
        nnus-article--highlight-headers t
        nnus-article--highlight-citation t
        nnus-article--highlight-signature t
        nnus-article--emphasis-p nnus-article-emphasize
        nnus-article--buttonize-body nnus-article-display-buttonized
        nnus-article--buttonize-headers nil
        nnus-article--header-attachments nil
        nnus-article--show-images t
        nnus-article--mime-buttons-all nil
        nnus-article--inlined-parts nil))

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
         &optional wash prefer preserve-pos)
  "Apply `article.get' RES and BLOB for AID into BUF and SUMMARY-BUF.
Records HEADERS-MODE, RAW-MODE, CHARSET, WASH, and PREFER on BUF and
refreshes (keeping scroll position when PRESERVE-POS is non-nil)."
  (when (buffer-live-p summary-buf)
    (with-current-buffer summary-buf
      (when (fboundp 'nnus-summary--apply-article-selection)
        (nnus-summary--apply-article-selection aid res))))
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (let ((hide-cit (and wash (plist-get wash :hide_citation))))
        (setq nnus-article--summary summary-buf
              nnus-article--aid aid
              nnus-article--state (or (plist-get res :state) 2)
              nnus-article--mime-class
              (or (plist-get res :mime_class) 0)
              nnus-article--date-epoch (plist-get res :date_epoch)
              nnus-article--headers-mode headers-mode
              nnus-article--raw-mode (and raw-mode t)
              nnus-article--charset charset
              nnus-article--wash wash
              nnus-article--prefer prefer
              nnus-article--headers
              (append (or (plist-get res :headers) []) nil)
              nnus-article--parts
              (nnus-article--decode-parts
               (or (plist-get res :parts) []) blob raw-mode hide-cit)
              nnus-article--status nil)
        (nnus-article--refresh-buffer buf preserve-pos)))))

(defun nnus-article--apply-error (buf summary-buf aid err-msg)
  "Display ERR-MSG for AID in BUF linked to SUMMARY-BUF."
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (setq nnus-article--summary summary-buf
            nnus-article--aid aid
            nnus-article--headers nil
            nnus-article--parts nil
            nnus-article--status
            (format "[Article %d unavailable: %s]" aid err-msg))
      (nnus-article--refresh-buffer buf nil)))
  (message "Article %d unavailable: %s" aid err-msg))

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
or SYNC is non-nil (or `nnus-remote-wait-policy' waits), use the
synchronous fast path; otherwise fetch asynchronously without
blocking Emacs.  Optional ON-READY runs with the article buffer once
rendering succeeds."
  (let* ((buf (nnus-article--ensure-buffer summary-buf))
         (same-aid (eql aid (with-current-buffer buf nnus-article--aid)))
         (eff-headers nil)
         (eff-wash nil)
         (eff-prefer nil))
    (with-current-buffer buf
      (when (and (not keep-wash) (or reset-wash (not same-aid)))
        (nnus-article--reset-transient-state))
      (setq eff-headers
            (or headers
                (if (and (not keep-wash) (not same-aid))
                    (if nnus-article-verbose-headers 'all 'standard)
                  nnus-article--headers-mode)
                (if nnus-article-verbose-headers 'all 'standard))
            eff-wash (if wash wash nnus-article--wash)
            eff-prefer (or prefer nnus-article--prefer)))
    (let* ((eff-qf (if (null quote-fold)
                       nnus-article-fold-quotes
                     (not (eq quote-fold :false))))
           (wire-wash (nnus-article--wire-wash eff-wash))
           (params (list :aid aid
                         :headers (pcase eff-headers
                                    ('all "all")
                                    ('none "none")
                                    (_ "standard"))
                         :raw (if raw t :false)
                         :quote_fold (if eff-qf t :false)
                         :select (if select t :false)
                         :fetch t))
           (seq nil)
           (do-sync (or sync
                        fetched-p
                        (and (fboundp 'nnus-ipc-should-wait-p)
                             (nnus-ipc-should-wait-p t nil)))))
      (when view
        (setq params (plist-put params :view view)))
      (when group
        (setq params (plist-put params :group group)))
      (when (and (stringp charset) (not (string-empty-p charset)))
        (setq params (plist-put params :charset charset)))
      (when wire-wash
        (setq params (plist-put params :wash wire-wash)))
      (when eff-prefer
        (setq params (plist-put params :prefer eff-prefer)))
      (with-current-buffer buf
        (setq nnus-article--request-seq
              (1+ nnus-article--request-seq)
              seq nnus-article--request-seq))
      (if do-sync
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
             nil))
        (with-current-buffer buf
          (setq nnus-article--aid aid
                nnus-article--headers nil
                nnus-article--parts nil
                nnus-article--status
                (format "[Fetching article %d%s...]"
                        aid
                        (if (and (stringp subject)
                                 (not (string-empty-p subject)))
                            (format ": %s" subject)
                          "")))
          (nnus-article--refresh-buffer buf nil))
        (nnus-ipc-call-async
         "article.get" params
         (lambda (res blob)
           (when (buffer-live-p summary-buf)
             (with-current-buffer summary-buf
               (when (fboundp 'nnus-summary--apply-article-selection)
                 (nnus-summary--apply-article-selection aid res))))
           (when (and (buffer-live-p buf)
                      (eql seq (buffer-local-value
                                'nnus-article--request-seq buf)))
             (nnus-article--apply-result
              buf summary-buf aid res blob
              eff-headers raw charset
              eff-wash eff-prefer preserve-pos)
             (when (functionp on-ready)
               (funcall on-ready buf))))
         (lambda (err-obj)
           (when (and (buffer-live-p buf)
                      (eql seq (buffer-local-value
                                'nnus-article--request-seq buf)))
             (nnus-article--apply-error
              buf summary-buf aid
              (or (plist-get err-obj :msg)
                  (plist-get err-obj :code)
                  "fetch failed")))))
        'pending))))

(defun nnus-article-close ()
  "Close `*nnus-article*' and remove its dedicated role window."
  (let ((awin (nnus-window-find-role 'article))
        (abuf (get-buffer nnus-article-buffer-name)))
    (when (and (window-live-p awin)
               (> (length (window-list nil 'no-minibuf)) 1))
      (delete-window awin))
    (when (buffer-live-p abuf)
      (kill-buffer abuf))))

;;;; Declarative article washing and display toggles

(defun nnus-article--wash-context ()
  "Return `(SUMMARY-BUF ART-BUF AID SAME-P FETCHED-P)' for washing.
Signals `user-error' if no article is selected or under Summary point."
  (let* ((sum
          (cond
           ((derived-mode-p 'nnus-summary-mode) (current-buffer))
           ((derived-mode-p 'nnus-article-mode) nnus-article--summary)
           (t (get-buffer nnus-summary-buffer-name))))
         (existing (get-buffer nnus-article-buffer-name))
         (aid
          (cond
           ((derived-mode-p 'nnus-summary-mode)
            (nnus-summary--aid-at-point))
           ((derived-mode-p 'nnus-article-mode) nnus-article--aid)
           ((buffer-live-p existing)
            (buffer-local-value 'nnus-article--aid existing))
           ((buffer-live-p sum)
            (with-current-buffer sum (nnus-summary--aid-at-point)))
           (t nil))))
    (unless aid
      (user-error "No article selected"))
    (let* ((abuf (nnus-article--ensure-buffer sum))
           (same-p (and (eql aid (buffer-local-value
                                  'nnus-article--aid abuf))
                        (null (buffer-local-value
                               'nnus-article--status abuf))))
           (fetched-p
            (or (and same-p
                     (>= (buffer-local-value
                          'nnus-article--state abuf)
                         2))
                (and (buffer-live-p sum)
                     (with-current-buffer sum
                       (let ((row (nnus-summary--row-at-point)))
                         (and row
                              (eql (nnus-summary--row-aid row) aid)
                              (/= (logand
                                   (nnus-summary--row-mflags row)
                                   nnus-summary--mflag-fetched)
                                  0))))))))
      (unless same-p
        (with-current-buffer abuf
          (nnus-article--reset-transient-state)))
      (list sum abuf aid same-p fetched-p))))

(defun nnus-article--redisplay-washed (ctx &optional preserve-pos)
  "Redisplay the article described by CTX using current wash state.
When PRESERVE-POS is non-nil, keep `*nnus-article*' scroll position."
  (let* ((sum (nth 0 ctx))
         (abuf (nth 1 ctx))
         (aid (nth 2 ctx))
         (same-p (nth 3 ctx))
         (fetched-p (nth 4 ctx))
         (view (and (buffer-live-p sum)
                    (buffer-local-value 'nnus-summary--view sum)))
         (gid (and (buffer-live-p sum)
                   (buffer-local-value 'nnus-summary--gid sum)))
         (hdrs (buffer-local-value 'nnus-article--headers-mode abuf))
         (cs (buffer-local-value 'nnus-article--charset abuf))
         (wash (buffer-local-value 'nnus-article--wash abuf))
         (pref (buffer-local-value 'nnus-article--prefer abuf)))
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

(defun nnus-article--toggle-wash-bool (key label &optional arg)
  "Toggle daemon wash boolean KEY, redisplay, and report LABEL.
Optional prefix ARG forces on (positive) or off (non-positive)."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (eq (plist-get nnus-article--wash key) t)))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setq nnus-article--wash
              (if next
                  (plist-put (copy-sequence nnus-article--wash) key t)
                (nnus-article--plist-delete nnus-article--wash key)))))
    (nnus-article--redisplay-washed ctx t)
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article--set-wash-date (mode label)
  "Set daemon wash date format to MODE and report LABEL."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setq nnus-article--date-user-p nil
            nnus-article--wash
            (plist-put (copy-sequence nnus-article--wash) :date mode)))
    (nnus-article--redisplay-washed ctx t)
    (message "Article date format: %s" label)))

(defun nnus-article--set-header-fold (mode label)
  "Set daemon wash header folding mode to MODE and report LABEL."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setq nnus-article--wash
            (plist-put (copy-sequence nnus-article--wash)
                       :header_fold mode)))
    (nnus-article--redisplay-washed ctx t)
    (message "Article headers: %s" label)))

(defun nnus-article--toggle-hide-citation (mode label &optional arg)
  "Toggle citation hiding MODE (`all', `maybe', `followups') with ARG.
LABEL describes the active hiding scope."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (plist-get nnus-article--wash :hide_citation)))
        (setq next
              (cond
               ((and (integerp arg) (< arg 0)) "show")
               ((eq arg '-) "show")
               ((and arg (not (equal arg 0))) mode)
               ((equal cur mode) "show")
               (t mode)))
        (setq nnus-article--wash
              (plist-put (copy-sequence nnus-article--wash)
                         :hide_citation next))))
    (nnus-article--redisplay-washed ctx t)
    (message "%s: %s" label (if (equal next "show") "shown" "hidden"))
    next))

(defun nnus-article--toggle-display-var (var-sym label &optional arg)
  "Toggle pure-display buffer-local VAR-SYM in `*nnus-article*'.
Reports LABEL and honors numeric prefix ARG without issuing an RPC
when the current article is already rendered."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next nil))
    (with-current-buffer abuf
      (setq next (nnus-article--wash-bool-target
                  (symbol-value var-sym) arg))
      (set var-sym next))
    (if same-p
        (nnus-article--refresh-buffer abuf t)
      (nnus-article--redisplay-washed ctx nil))
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article--apply-caesar (&optional arg)
  "Apply or toggle Caesar cipher rotation by ARG (default 13)."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (shift (if arg
                    (mod (prefix-numeric-value arg) 26)
                  13))
         (active nil))
    (with-current-buffer abuf
      (let ((cur (plist-get nnus-article--wash :caesar)))
        (cond
         ((or (= shift 0) (and (null arg) (eql cur 13)))
          (setq nnus-article--wash
                (nnus-article--plist-delete
                 nnus-article--wash :caesar)
                active nil))
         (t
          (setq nnus-article--wash
                (plist-put (copy-sequence nnus-article--wash)
                           :caesar shift)
                active shift)))))
    (nnus-article--redisplay-washed ctx t)
    (if active
        (message "Caesar rotation: +%d" active)
      (message "Caesar rotation: off"))
    active))

(defun nnus-article--apply-headers-mode (mode)
  "Switch `*nnus-article*' header visibility to MODE and redisplay."
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (setq nnus-article--headers-mode mode))
    (nnus-article--redisplay-washed ctx t)))

;; Whitespace & empty-line washing (`W E *`).

;;;###autoload
(defun nnus-article-remove-leading-whitespace (&optional arg)
  "Collapse excessive whitespace in article headers (`W E w').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :remove_header_whitespace "Header whitespace cleanup" arg))

;;;###autoload
(defun nnus-article-strip-trailing-space (&optional arg)
  "Strip trailing spaces from body lines (`W E e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :trailing_space "Strip trailing space" arg))

;;;###autoload
(defun nnus-article-strip-leading-space (&optional arg)
  "Strip leading spaces from body lines (`W E s').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :leading_space "Strip leading space" arg))

;;;###autoload
(defun nnus-article-strip-all-blank-lines (&optional arg)
  "Strip all blank lines from article prose (`W E A').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :all_blank_lines "Strip all blank lines" arg))

;;;###autoload
(defun nnus-article-strip-blank-lines (&optional arg)
  "Strip leading, trailing, and duplicate blank lines (`W E a').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :blank_lines "Strip blank lines" arg))

;;;###autoload
(defun nnus-article-strip-multiple-blank-lines (&optional arg)
  "Collapse consecutive blank lines into single blanks (`W E m').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :multiple_blank_lines "Collapse blank lines" arg))

;;;###autoload
(defun nnus-article-strip-leading-blank-lines (&optional arg)
  "Strip leading blank lines from article prose (`W E l').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :leading_blank "Strip leading blank lines" arg))

;;;###autoload
(defun nnus-article-remove-trailing-blank-lines (&optional arg)
  "Strip trailing blank lines from article prose (`W E t').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :trailing_blank "Strip trailing blank lines" arg))

;; Date formatting washing (`W T *`).

;;;###autoload
(defun nnus-article-date-user ()
  "Format the Date header using `nnus-article-date-user-format'."
  (interactive)
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx)))
    (with-current-buffer abuf
      (setq nnus-article--date-user-p t
            nnus-article--wash
            (nnus-article--plist-delete nnus-article--wash :date)))
    (if same-p
        (nnus-article--refresh-buffer abuf t)
      (nnus-article--redisplay-washed ctx nil))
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
  (nnus-article--toggle-wash-bool
   :view_all_parts "View all MIME alternatives" arg))

;;;###autoload
(defun nnus-article-buttonize-attachments-in-header (&optional arg)
  "Toggle clickable attachment buttons below headers (`W M h').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--header-attachments "Header attachment buttons" arg))

(defvar nnus-article--common-charsets
  '("utf-8" "gbk" "gb18030" "big5" "iso-8859-1"
    "windows-1252" "shift_jis" "euc-jp" "euc-kr" "koi8-r")
  "Common IANA MIME charsets offered when overriding decoding.")

(defun nnus-article--charset-completion-table ()
  "Return a completion table for IANA MIME charset names.
Declares explicit `nnus-mime-charset' metadata so minibuffer
annotators do not mistake IANA labels for MULE charset symbols."
  (lambda (string pred action)
    (if (eq action 'metadata)
        '(metadata (category . nnus-mime-charset))
      (complete-with-action
       action nnus-article--common-charsets string pred))))

(defun nnus-article--read-charset (prompt)
  "Read an IANA MIME charset name from the minibuffer with PROMPT."
  (completing-read
   prompt (nnus-article--charset-completion-table) nil nil))

;;;###autoload
(defun nnus-article-decode-charset (&optional charset)
  "Redisplay the current article using explicit CHARSET (`W M c')."
  (interactive
   (list (nnus-article--read-charset "Charset override: ")))
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (val (and (stringp charset) (string-trim charset))))
    (with-current-buffer abuf
      (setq nnus-article--charset
            (if (and val (not (string-empty-p val))) val nil)))
    (nnus-article--redisplay-washed ctx t)
    (message "Article charset: %s"
             (or (buffer-local-value 'nnus-article--charset abuf)
                 "auto"))))

;;;###autoload
(defun nnus-article-decode-mime-words (&optional arg)
  "Toggle RFC 2047 MIME encoded-word decoding (`W M w').
With prefix ARG, positive enables decoding and non-positive shows
raw undecoded header words."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (not (eq (plist-get nnus-article--wash
                                     :decode_mime_words)
                          :false))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setq nnus-article--wash
              (if next
                  (nnus-article--plist-delete
                   nnus-article--wash :decode_mime_words)
                (plist-put (copy-sequence nnus-article--wash)
                           :decode_mime_words :false)))))
    (nnus-article--redisplay-washed ctx t)
    (message "MIME word decoding: %s" (if next "on" "off"))
    next))

;; Display & image washing (`W D *`).

;;;###autoload
(defun nnus-article-toggle-fonts (&optional arg)
  "Toggle proportional fonts for rendered HTML prose (`W D F').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next (nnus-article--wash-bool-target
                nnus-article-proportional-fonts arg)))
    (setq nnus-article-proportional-fonts next)
    (if same-p
        (nnus-article--refresh-buffer abuf t)
      (nnus-article--redisplay-washed ctx nil))
    (message "HTML proportional fonts: %s" (if next "on" "off"))
    next))

;;;###autoload
(defun nnus-article-show-images ()
  "Show inline images in `*nnus-article*' (`W D W')."
  (interactive)
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (need-fetch nil))
    (with-current-buffer abuf
      (setq need-fetch
            (and (eq (plist-get nnus-article--wash :remove_images) t)
                 (not (seq-some
                       (lambda (p)
                         (equal (plist-get p :kind) "image"))
                       nnus-article--parts)))
            nnus-article--show-images t
            nnus-article--wash
            (nnus-article--plist-delete
             nnus-article--wash :remove_images)))
    (if (and same-p (not need-fetch))
        (nnus-article--refresh-buffer abuf t)
      (nnus-article--redisplay-washed ctx t))
    (message "Article inline images: shown")))

;;;###autoload
(defun nnus-article-remove-images ()
  "Remove inline images from `*nnus-article*' (`W D D')."
  (interactive)
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx)))
    (with-current-buffer abuf
      (setq nnus-article--show-images nil
            nnus-article--wash
            (plist-put (copy-sequence nnus-article--wash)
                       :remove_images t)))
    (if same-p
        (nnus-article--refresh-buffer abuf t)
      (nnus-article--redisplay-washed ctx nil))
    (message "Article inline images: hidden")))

;;;###autoload
(defun nnus-article-emojize-symbols (&optional arg)
  "Toggle emoji presentation on supported Unicode symbols (`W D e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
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
  (let* ((ctx (nnus-article--wash-context))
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
        (nnus-article--refresh-buffer abuf t)
      (nnus-article--redisplay-washed ctx nil))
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
  (nnus-article--toggle-wash-bool
   :signature_hide "Hide signature" arg))

;;;###autoload
(defun nnus-article-hide-pem (&optional arg)
  "Toggle hiding inline PEM and OpenPGP armor blocks (`W W P').
With prefix ARG, positive hides and non-positive restores."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :hide_pem "Hide PEM/PGP armor" arg))

;;;###autoload
(defun nnus-article-strip-banner (&optional arg)
  "Toggle stripping mailing-list footer banners (`W W B').
With prefix ARG, positive strips and non-positive restores."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :strip_banner "Strip banner" arg))

;;;###autoload
(defun nnus-article-hide-list-identifiers (&optional arg)
  "Toggle hiding mailing-list `[tag]' prefixes in Subject (`W W l').
With prefix ARG, positive hides and non-positive restores."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :hide_list_identifiers "Hide list identifiers" arg))

;;;###autoload
(defun nnus-article-hide-boring-headers (&optional arg)
  "Hide boring headers by switching to standard header mode (`W W b').
With negative prefix ARG, show all RFC 5322 headers instead."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next (if (or (eq arg '-) (and (integerp arg) (< arg 0)))
                   'all
                 'standard)))
    (with-current-buffer abuf
      (setq nnus-article--headers-mode next))
    (nnus-article--redisplay-washed ctx t)
    (message "Article headers: %s" next)))

;;;###autoload
(defun nnus-article-hide-headers (&optional arg)
  "Hide unwanted headers (`all' -> `standard') or toggle all headers.
When currently displaying full headers, switch back to standard
headers; when already showing standard headers, hide all headers; when
hidden, restore them.  With negative ARG, restore headers."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (setq next
            (cond
             ((or (eq arg '-) (and (integerp arg) (< arg 0)))
              (if nnus-article-verbose-headers 'all 'standard))
             ((and (consp arg) (>= (car arg) 16)) 'none)
             ((eq nnus-article--headers-mode 'all) 'standard)
             ((eq nnus-article--headers-mode 'none)
              (if nnus-article-verbose-headers 'all 'standard))
             (t 'none))
            nnus-article--headers-mode next))
    (nnus-article--redisplay-washed ctx t)
    (message "Article headers: %s" next)))

;;;###autoload
(defun nnus-article-hide (&optional arg)
  "Toggle hiding gruft (headers, quotes, sig, PEM, banners) (`W W a').
With positive ARG, hide all gruft; with negative ARG, restore."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (hide-p nil))
    (with-current-buffer abuf
      (let ((active
             (and (eq (plist-get nnus-article--wash :signature_hide) t)
                  (eq (plist-get nnus-article--wash :hide_pem) t)
                  (eq (plist-get nnus-article--wash :strip_banner) t))))
        (setq hide-p (nnus-article--wash-bool-target active arg))
        (if hide-p
            (let ((w (copy-sequence nnus-article--wash)))
              (setq w (plist-put w :hide_citation "all")
                    w (plist-put w :signature_hide t)
                    w (plist-put w :hide_pem t)
                    w (plist-put w :strip_banner t)
                    w (plist-put w :hide_list_identifiers t)
                    nnus-article--wash w
                    nnus-article--headers-mode 'standard))
          (let ((w nnus-article--wash))
            (dolist (k '(:signature_hide :hide_pem :strip_banner
                                         :hide_list_identifiers))
              (setq w (nnus-article--plist-delete w k)))
            (setq w (plist-put (copy-sequence w)
                               :hide_citation "show")
                  nnus-article--wash w
                  nnus-article--headers-mode
                  (if nnus-article-verbose-headers 'all 'standard))))))
    (nnus-article--redisplay-washed ctx t)
    (message "Hide article gruft: %s" (if hide-p "on" "off"))
    hide-p))

;; Outlook deuglification (`W Y *`).

;;;###autoload
(defun nnus-article-outlook-deuglify (&optional arg)
  "Toggle full Outlook deuglification (unwrap, attrib, cite) (`W Y f').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (and (eq (plist-get nnus-article--wash
                                     :outlook_unwrap)
                          t)
                      (eq (plist-get nnus-article--wash
                                     :outlook_attribution)
                          t)
                      (eq (plist-get nnus-article--wash
                                     :outlook_citation)
                          t))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (if next
            (let ((w (copy-sequence nnus-article--wash)))
              (setq w (plist-put w :outlook_unwrap t)
                    w (plist-put w :outlook_attribution t)
                    w (plist-put w :outlook_citation t)
                    nnus-article--wash w))
          (let ((w nnus-article--wash))
            (dolist (k '(:outlook_unwrap :outlook_attribution
                                         :outlook_citation))
              (setq w (nnus-article--plist-delete w k)))
            (setq nnus-article--wash w)))))
    (nnus-article--redisplay-washed ctx t)
    (message "Outlook deuglify: %s" (if next "on" "off"))
    next))

;;;###autoload
(defun nnus-article-outlook-rearrange-citation (&optional arg)
  "Toggle Outlook top-posted citation rearrangement (`W Y c').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :outlook_citation "Outlook rearrange citation" arg))

;;;###autoload
(defun nnus-article-outlook-repair-attribution (&optional arg)
  "Toggle Outlook attribution repair (`W Y a').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :outlook_attribution "Outlook repair attribution" arg))

;;;###autoload
(defun nnus-article-outlook-unwrap-lines (&optional arg)
  "Toggle unwrapping broken Outlook citation lines (`W Y u').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :outlook_unwrap "Outlook unwrap citation lines" arg))

;; Single-key article washing commands (`W <x>`).

;;;###autoload
(defun nnus-article-wash-html (&optional arg)
  "Toggle between rendered HTML text and raw HTML source (`W h').
With positive ARG, show raw HTML source; with non-positive ARG, show
rendered HTML."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let* ((cur (eq (plist-get nnus-article--wash :html_source) t))
             (has-html-part
              (seq-some (lambda (p)
                          (equal (plist-get p :mime) "text/html"))
                        nnus-article--parts)))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setq nnus-article--wash
              (if next
                  (plist-put (copy-sequence nnus-article--wash)
                             :html_source t)
                (nnus-article--plist-delete
                 nnus-article--wash :html_source)))
        (cond
         ((and next (not has-html-part))
          (setq nnus-article--prefer ["text/html" "text/plain"]))
         ((not next)
          (setq nnus-article--prefer nil)))))
    (nnus-article--redisplay-washed ctx t)
    (message "HTML view: %s" (if next "raw source" "rendered"))
    next))

;;;###autoload
(defun nnus-article-treat-non-ascii (&optional arg)
  "Toggle transliterating non-ASCII Unicode characters (`W U').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :non_ascii "Non-ASCII transliteration" arg))

;;;###autoload
(defun nnus-article-treat-smartquotes (&optional arg)
  "Toggle replacing smartquotes and C1 punctuation (`W d').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :smartquotes "Smartquotes translation" arg))

;;;###autoload
(defun nnus-article-strip-headers-in-body (&optional arg)
  "Toggle stripping embedded header blocks from body (`W a').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :strip_headers_in_body "Strip body headers" arg))

;;;###autoload
(defun nnus-article-treat-ansi-sequences (&optional arg)
  "Toggle stripping ANSI terminal escape sequences (`W A').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :ansi "Strip ANSI escapes" arg))

;;;###autoload
(defun nnus-article-decode-hz (&optional arg)
  "Toggle HZ-GB-2312 (`~{...~}') decoding (`W Z').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :hz "HZ-GB-2312 decode" arg))

;;;###autoload
(defun nnus-article-de-base64-unreadable (&optional arg)
  "Toggle decoding raw Base64 blocks in body text (`W 6').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :base64 "Base64 body decode" arg))

;;;###autoload
(defun nnus-article-de-quoted-unreadable (&optional arg)
  "Toggle decoding raw Quoted-Printable runs in body text (`W q').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :qp "Quoted-Printable body decode" arg))

;;;###autoload
(defun nnus-article-remove-cr (&optional arg)
  "Toggle removing stray carriage-return characters (`W c').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :cr "Remove carriage returns" arg))

;;;###autoload
(defun nnus-article-capitalize-sentences (&optional arg)
  "Toggle capitalizing sentence-initial words (`W C').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :capitalize "Capitalize sentences" arg))

;;;###autoload
(defun nnus-article-toggle-truncate-lines (&optional arg)
  "Toggle `truncate-lines' inside `*nnus-article*' (`W L').
With prefix ARG, positive enables truncation and non-positive wraps."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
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
  (nnus-article--toggle-wash-bool
   :fill_long_lines "Fill long lines" arg))

;;;###autoload
(defun nnus-article-fill-cited-article (&optional arg)
  "Toggle refilling cited and prose paragraphs (`W w').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :fill_cited "Fill cited article" arg))

;;;###autoload
(defun nnus-article-emphasize (&optional arg)
  "Toggle `*bold*', `/italic/', and `_underline_' emphasis (`W e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--emphasis-p "Article emphasis" arg))

;;;###autoload
(defun nnus-article-treat-overstrike (&optional arg)
  "Toggle resolving backspace overstrike sequences (`W o').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-wash-bool
   :overstrike "Overstrike cleanup" arg))

;;;###autoload
(defun nnus-article-add-buttons-to-head (&optional arg)
  "Toggle clickable URL and email buttons in article headers (`W B').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--buttonize-headers "Header buttons" arg))

;;;###autoload
(defun nnus-article-add-buttons (&optional arg)
  "Toggle clickable URL and fold buttons in article body (`W b').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-display-var
   'nnus-article--buttonize-body "Article buttons" arg))

;;;; MIME parts, buttons, and saving (`K *`, `b`, button map)

(defvar nnus-article--common-mime-types
  '("text/plain" "text/html" "text/x-diff" "text/x-patch"
    "text/markdown" "application/json" "application/xml"
    "application/pdf" "application/octet-stream"
    "image/png" "image/jpeg" "image/gif" "image/webp")
  "Common MIME media types offered for part type reinterpretation.")

(defun nnus-article--sanitize-filename (name)
  "Sanitize attachment filename NAME to a safe single basename."
  (let* ((base (file-name-nondirectory (or name "")))
         (clean (replace-regexp-in-string
                 "[^[:alnum:]._+-]" "_" base)))
    (if (or (string-empty-p clean)
            (member clean '("." "..")))
        "part.bin"
      clean)))

(defun nnus-article--default-part-filename (aid part)
  "Compute a safe default filename for AID and MIME PART plist."
  (let ((name (plist-get part :name))
        (pid (or (plist-get part :id) 1))
        (mime (or (plist-get part :mime) "application/octet-stream")))
    (if (and (stringp name) (not (string-empty-p name)))
        (nnus-article--sanitize-filename name)
      (let ((ext (pcase mime
                   ("text/plain" "txt")
                   ("text/html" "html")
                   ((or "text/x-diff" "text/x-patch") "patch")
                   ("application/pdf" "pdf")
                   ("application/json" "json")
                   ("image/png" "png")
                   ((or "image/jpeg" "image/jpg") "jpg")
                   ("image/gif" "gif")
                   (_ "bin"))))
        (format "article-%d-part-%d.%s" aid pid ext)))))

(defun nnus-article--ensure-part-context (&optional part-num)
  "Return `(CTX PART)' for PART-NUM (or part at point / first part).
Ensures `*nnus-article*' has decoded the selected article before
resolving PART.  Signals `user-error' if PART-NUM does not exist."
  (let* ((ctx (nnus-article--wash-context))
         (sum (nth 0 ctx))
         (abuf (nth 1 ctx))
         (aid (nth 2 ctx))
         (same-p (nth 3 ctx))
         (fetched-p (nth 4 ctx)))
    (unless same-p
      (nnus-article-display
       sum aid
       :select nil
       :view (and (buffer-live-p sum)
                  (buffer-local-value 'nnus-summary--view sum))
       :group (and (buffer-live-p sum)
                   (buffer-local-value 'nnus-summary--gid sum))
       :fetched-p fetched-p
       :sync t)
      (setf (nth 3 ctx) t))
    (with-current-buffer abuf
      (let* ((parts nnus-article--parts)
             (pid (cond
                   ((integerp part-num) part-num)
                   ((get-text-property (point) 'nnus-part-id))
                   (parts (plist-get (car parts) :id))
                   (t nil)))
             (part (and pid
                        (seq-find
                         (lambda (p) (eql (plist-get p :id) pid))
                         parts))))
        (unless part
          (user-error "No such MIME part: %s" (or pid "none")))
        (list ctx part)))))

(defun nnus-article--sync-saved-mark (sum aid res)
  "Reflect `article.part' RES saved-mark updates into SUM for AID."
  (when (and (buffer-live-p sum)
             (or (eq (plist-get res :saved_marked) t)
                 (integerp (plist-get res :mflags))))
    (with-current-buffer sum
      (let ((new-mf (plist-get res :mflags)))
        (if (integerp new-mf)
            (nnus-summary--apply-local-mflags
             (vector aid) (lambda (_old) new-mf))
          (nnus-summary--apply-local-mflags
           (vector aid)
           (lambda (old) (logior old nnus-summary--mflag-saved))))))))

(defun nnus-article--call-part-rpc (ctx op &rest extra)
  "Invoke `article.part' for CTX with operation OP and EXTRA params.
Returns `(RESULT . BLOB)' and syncs `mark[saved]' into Summary."
  (let* ((sum (nth 0 ctx))
         (abuf (nth 1 ctx))
         (aid (nth 2 ctx))
         (view (and (buffer-live-p sum)
                    (buffer-local-value 'nnus-summary--view sum)))
         (gid (and (buffer-live-p sum)
                   (buffer-local-value 'nnus-summary--gid sum)))
         (wash (buffer-local-value 'nnus-article--wash abuf))
         (pref (buffer-local-value 'nnus-article--prefer abuf))
         (params (list :aid aid :op op :fetch t)))
    (when view
      (setq params (plist-put params :view view)))
    (when gid
      (setq params (plist-put params :group gid)))
    (when pref
      (setq params (plist-put params :prefer pref)))
    (when (eq (plist-get wash :view_all_parts) t)
      (setq params (plist-put params :view_all_parts t)))
    (when (eq (plist-get wash :repair_multipart) t)
      (setq params (plist-put params :repair_multipart t)))
    (let ((tail extra))
      (while tail
        (setq params (plist-put params (car tail) (cadr tail)))
        (setq tail (cddr tail))))
    (let* ((reply (nnus-ipc-call "article.part" params))
           (res (car reply)))
      (nnus-article--sync-saved-mark sum aid res)
      reply)))

(defun nnus-article--read-unibyte-file (file)
  "Read raw unibyte bytes from staged FILE."
  (with-temp-buffer
    (set-buffer-multibyte nil)
    (insert-file-contents-literally file)
    (buffer-string)))

(defun nnus-article--reply-bytes (reply)
  "Extract `(KIND . PAYLOAD)' from `article.part' REPLY.
KIND is `notice' (with UTF-8 text PAYLOAD) or `bytes' (unibyte string)."
  (let* ((res (car reply))
         (blob (cdr reply))
         (mode (plist-get res :mode))
         (file (plist-get res :file)))
    (cond
     ((equal mode "notice")
      (cons 'notice
            (decode-coding-string (or blob "") 'utf-8-unix)))
     ((and (equal mode "stage")
           (stringp file)
           (file-readable-p file))
      (cons 'bytes (nnus-article--read-unibyte-file file)))
     (t
      (cons 'bytes (or blob ""))))))

(defun nnus-article--text-mime-p (mime)
  "Return non-nil when MIME is normally viewable as inline text."
  (let ((m (downcase (or mime ""))))
    (or (string-prefix-p "text/" m)
        (string-prefix-p "message/" m)
        (member m '("application/json" "application/xml"
                    "application/javascript" "application/x-sh"
                    "application/pgp-signature"
                    "application/pgp-keys")))))

(defun nnus-article--save-part-internal (ctx part &optional dest)
  "Save MIME PART in CTX to DEST (prompting when nil) via `article.part'."
  (let* ((aid (nth 2 ctx))
         (pid (plist-get part :id))
         (def-dir (or nnus-article-save-directory default-directory))
         (def-name (nnus-article--default-part-filename aid part))
         (target
          (or dest
              (read-file-name
               (format "Save MIME part #%d to: " pid)
               (file-name-as-directory def-dir)
               (expand-file-name def-name def-dir)
               nil def-name)))
         (expanded (expand-file-name target))
         (final (if (file-directory-p expanded)
                    (expand-file-name def-name expanded)
                  expanded))
         (reply (nnus-article--call-part-rpc
                 ctx "save"
                 :part pid
                 :format "part"
                 :dest final
                 :append :false
                 :mark_saved t))
         (res (car reply)))
    (message "Saved MIME part #%d to %s (%d bytes)"
             pid final (or (plist-get res :bytes) 0))
    res))

(defun nnus-article--inline-part-internal
    (ctx part &optional op extra-key extra-val force-show)
  "Toggle or render MIME PART in CTX inline in `*nnus-article*'.
OP defaults to \"inline\"; optional EXTRA-KEY/EXTRA-VAL pass `:mime'
or `:charset'.  When FORCE-SHOW is nil and PART is already inlined,
collapse it."
  (let* ((abuf (nth 1 ctx))
         (pid (plist-get part :id))
         (already (with-current-buffer abuf
                    (assq pid nnus-article--inlined-parts))))
    (if (and already (not force-show))
        (progn
          (with-current-buffer abuf
            (setq nnus-article--inlined-parts
                  (assq-delete-all pid nnus-article--inlined-parts)))
          (nnus-article--refresh-buffer abuf t)
          (message "Hid inlined MIME part #%d" pid)
          nil)
      (let* ((rpc-args (append (list :part pid)
                               (when extra-key
                                 (list extra-key extra-val))))
             (reply (apply #'nnus-article--call-part-rpc
                           ctx (or op "inline") rpc-args))
             (res (car reply))
             (got (nnus-article--reply-bytes reply))
             (notice-p (eq (car got) 'notice))
             (text (if notice-p
                       (cdr got)
                     (decode-coding-string (cdr got) 'utf-8-unix)))
             (mime (or (plist-get res :mime)
                       (plist-get part :mime)
                       "text/plain"))
             (bytes (or (plist-get res :bytes) (string-bytes text))))
        (with-current-buffer abuf
          (setq nnus-article--inlined-parts
                (cons (cons pid (list :text text
                                      :mime mime
                                      :bytes bytes
                                      :notice-p notice-p))
                      (assq-delete-all
                       pid nnus-article--inlined-parts))))
        (nnus-article--refresh-buffer abuf t)
        (if notice-p
            (message "%s" text)
          (message "Inlined MIME part #%d (%s, %d bytes)"
                   pid mime bytes))
        res))))

(defun nnus-article--copy-part-internal (ctx part)
  "Copy MIME PART in CTX into a dedicated buffer and display it."
  (let* ((aid (nth 2 ctx))
         (pid (plist-get part :id))
         (reply (nnus-article--call-part-rpc
                 ctx "view" :part pid))
         (res (car reply))
         (got (nnus-article--reply-bytes reply))
         (mime (or (plist-get res :mime)
                   (plist-get part :mime)
                   "application/octet-stream")))
    (when (eq (car got) 'notice)
      (user-error "%s" (cdr got)))
    (let* ((name (or (plist-get part :name)
                     (format "nnus-part-%d-%d" aid pid)))
           (buf (generate-new-buffer (format "*nnus-part: %s*" name)))
           (raw (cdr got)))
      (with-current-buffer buf
        (if (nnus-article--text-mime-p mime)
            (insert (decode-coding-string raw 'utf-8-unix))
          (set-buffer-multibyte nil)
          (insert raw))
        (goto-char (point-min)))
      (pop-to-buffer buf)
      (message "Copied MIME part #%d (%s) to %s"
               pid mime (buffer-name buf))
      buf)))

(defun nnus-article--pipe-bytes-to-command (bytes command &optional out)
  "Pipe unibyte BYTES asynchronously into shell COMMAND.
Output is collected in OUT buffer (default `*Shell Command Output*').
Returns the live child process without blocking Emacs."
  (let* ((out-name (or out "*Shell Command Output*"))
         (out-buf (get-buffer-create out-name))
         (proc nil))
    (with-current-buffer out-buf
      (let ((inhibit-read-only t))
        (erase-buffer)))
    (setq proc
          (make-process
           :name "nnus-pipe"
           :buffer out-buf
           :command (list shell-file-name shell-command-switch command)
           :coding '(utf-8-unix . binary)
           :connection-type 'pipe
           :noquery t
           :sentinel
           (lambda (p _event)
             (when (memq (process-status p) '(exit signal))
               (let ((code (process-exit-status p)))
                 (when (buffer-live-p out-buf)
                   (with-current-buffer out-buf
                     (goto-char (point-min))
                     (if (> (buffer-size) 0)
                         (display-buffer out-buf)
                       (message "Command `%s' finished (exit %s)"
                                command code)))))))))
    (when (process-live-p proc)
      (process-send-string proc bytes)
      (process-send-eof proc))
    proc))

(defun nnus-article--pipe-part-internal (ctx part &optional command)
  "Pipe MIME PART in CTX into shell COMMAND."
  (let* ((pid (plist-get part :id))
         (cmd (or command
                  (read-shell-command
                   (format "Shell command on part #%d: " pid))))
         (reply (nnus-article--call-part-rpc
                 ctx "pipe" :part pid))
         (got (nnus-article--reply-bytes reply)))
    (when (string-empty-p (string-trim cmd))
      (user-error "Shell command must not be empty"))
    (when (eq (car got) 'notice)
      (user-error "%s" (cdr got)))
    (nnus-article--pipe-bytes-to-command (cdr got) cmd)))

(defun nnus-article--resolve-external-viewer (mime)
  "Return viewer command string for MIME, or \"xdg-open\" fallback."
  (or nnus-mime-external-viewer
      (let ((info (and (fboundp 'mailcap-mime-info)
                       (ignore-errors (mailcap-mime-info mime)))))
        (cond
         ((stringp info) info)
         (t "xdg-open")))))

(defun nnus-article--launch-viewer (viewer file)
  "Launch external VIEWER command asynchronously on staged FILE."
  (if (string-match-p "%s" viewer)
      (let ((cmd (replace-regexp-in-string
                  "%s" (shell-quote-argument file) viewer t t)))
        (start-process-shell-command "nnus-mime-viewer" nil cmd))
    (let ((parts (split-string-and-unquote viewer)))
      (apply #'start-process
             "nnus-mime-viewer" nil
             (car parts) (append (cdr parts) (list file))))))

(defun nnus-article--view-part-externally-internal
    (ctx part &optional viewer-override)
  "Stage MIME PART in CTX under tmpfs and launch external viewer.
Refuses falling back to `/tmp' when `XDG_RUNTIME_DIR' is unavailable."
  (let* ((pid (plist-get part :id))
         (reply (nnus-article--call-part-rpc
                 ctx "view" :part pid))
         (res (car reply))
         (mode (plist-get res :mode))
         (file (plist-get res :file))
         (mime (or (plist-get res :mime)
                   (plist-get part :mime)
                   "application/octet-stream")))
    (cond
     ((equal mode "notice")
      (user-error "%s" (decode-coding-string (or (cdr reply) "")
                                             'utf-8-unix)))
     ((and (equal mode "stage")
           (stringp file)
           (file-readable-p file))
      (let ((viewer (or viewer-override
                        (nnus-article--resolve-external-viewer mime))))
        (nnus-article--launch-viewer viewer file)
        (message "Opened part #%d (%s) externally with %s"
                 pid mime viewer)))
     (t
      (user-error
       (concat "External viewer requires tmpfs staging "
               "($XDG_RUNTIME_DIR); use K o to save"))))))

(defun nnus-article--toggle-view-part (ctx part)
  "Toggle visibility or inline rendering of MIME PART in CTX."
  (let* ((abuf (nth 1 ctx))
         (pid (plist-get part :id))
         (kind (plist-get part :kind))
         (inlined (with-current-buffer abuf
                    (assq pid nnus-article--inlined-parts)))
         (is-att (or (equal kind "attachment")
                     (and (equal kind "image")
                          (not (and (stringp (plist-get part :file))
                                    (file-readable-p
                                     (plist-get part :file))))))))
    (cond
     (inlined
      (nnus-article--inline-part-internal ctx part))
     (is-att
      (nnus-article--inline-part-internal ctx part "inline" nil nil t))
     (t
      (with-current-buffer abuf
        (plist-put part :collapsed
                   (not (plist-get part :collapsed))))
      (nnus-article--refresh-buffer abuf t)
      (message "%s MIME part #%d"
               (if (plist-get part :collapsed) "Hid" "Displayed")
               pid)))))

(defun nnus-article--mime-button-action (button)
  "Default click/RET action for MIME part BUTTON."
  (let* ((pid (button-get button 'nnus-part-id))
         (pair (nnus-article--ensure-part-context pid)))
    (nnus-article--toggle-view-part (nth 0 pair) (nth 1 pair))))

(defun nnus-article--part-at-point ()
  "Return `(CTX PART)' for the MIME button at point in Article."
  (let* ((btn (button-at (point)))
         (pid (or (and btn (button-get btn 'nnus-part-id))
                  (get-text-property (point) 'nnus-part-id))))
    (unless pid
      (user-error "No MIME part button at point"))
    (nnus-article--ensure-part-context pid)))

(defun nnus-article--group-supports-strip-p ()
  "Return non-nil when the active group permits stripping MIME parts.
Read-only NNTP and archive servers never allow mutating remote posts."
  nil)

;;;###autoload
(defun nnus-article-press-button ()
  "Activate the MIME or article button at point (`RET')."
  (interactive)
  (let ((btn (button-at (point))))
    (cond
     ((and btn (button-get btn 'nnus-part-id))
      (nnus-article--mime-button-action btn))
     (btn (push-button))
     (t (user-error "No button at point")))))

;;;###autoload
(defun nnus-article-push-button (event)
  "Activate the MIME or article button clicked by mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (with-selected-window win
        (when (integerp pos)
          (goto-char pos))
        (nnus-article-press-button)))))

;;;###autoload
(defun nnus-mime-save-part (&optional filename)
  "Save the MIME part under point to FILENAME (`o' on MIME button)."
  (interactive)
  (let ((pair (nnus-article--part-at-point)))
    (nnus-article--save-part-internal (nth 0 pair) (nth 1 pair) filename)))

;;;###autoload
(defun nnus-mime-save-part-and-strip ()
  "Save the MIME part under point and replace it with an external body.
Refuses stripping on read-only NNTP groups, matching classic Gnus."
  (interactive)
  (let ((_pair (nnus-article--part-at-point)))
    (unless (nnus-article--group-supports-strip-p)
      (user-error
       "The current group does not support deleting of parts"))))

;;;###autoload
(defun nnus-mime-copy-part ()
  "Copy the MIME part under point into a new buffer (`c')."
  (interactive)
  (let ((pair (nnus-article--part-at-point)))
    (nnus-article--copy-part-internal (nth 0 pair) (nth 1 pair))))

;;;###autoload
(defun nnus-mime-inline-part ()
  "Toggle inlining the MIME part under point inside Article (`i')."
  (interactive)
  (let ((pair (nnus-article--part-at-point)))
    (nnus-article--inline-part-internal (nth 0 pair) (nth 1 pair))))

;;;###autoload
(defun nnus-mime-pipe-part (&optional command)
  "Pipe the MIME part under point to shell COMMAND (`|')."
  (interactive)
  (let ((pair (nnus-article--part-at-point)))
    (nnus-article--pipe-part-internal (nth 0 pair) (nth 1 pair) command)))

;;;###autoload
(defun nnus-mime-view-part-externally ()
  "View the MIME part under point using an external viewer (`e')."
  (interactive)
  (let ((pair (nnus-article--part-at-point)))
    (nnus-article--view-part-externally-internal
     (nth 0 pair) (nth 1 pair))))

;;;###autoload
(defun nnus-mime-view-part-internally ()
  "View the MIME part under point internally (`E').
Displays text parts inline; opens binary parts in a copy buffer or
falls back to an external viewer when staging is available."
  (interactive)
  (let* ((pair (nnus-article--part-at-point))
         (ctx (nth 0 pair))
         (part (nth 1 pair))
         (mime (plist-get part :mime)))
    (if (nnus-article--text-mime-p mime)
        (nnus-article--inline-part-internal ctx part "inline" nil nil t)
      (nnus-article--copy-part-internal ctx part))))

;;;###autoload
(defun nnus-mime-view-part (&optional command)
  "Interactively choose COMMAND to view the MIME part under point (`v')."
  (interactive)
  (let* ((pair (nnus-article--part-at-point))
         (ctx (nth 0 pair))
         (part (nth 1 pair))
         (mime (plist-get part :mime))
         (def (nnus-article--resolve-external-viewer mime))
         (cmd (or command
                  (read-shell-command
                   (format "View part #%d with command: "
                           (plist-get part :id))
                   def))))
    (nnus-article--view-part-externally-internal ctx part cmd)))

;;;###autoload
(defun nnus-mime-view-part-as-type (&optional mime-type)
  "View the MIME part under point reinterpreted as MIME-TYPE."
  (interactive
   (list (completing-read
          "View part as MIME type: "
          nnus-article--common-mime-types nil nil)))
  (let* ((pair (nnus-article--part-at-point))
         (ty (string-trim (or mime-type ""))))
    (when (string-empty-p ty)
      (user-error "MIME type must not be empty"))
    (nnus-article--inline-part-internal
     (nth 0 pair) (nth 1 pair) "as-type" :mime ty t)))

;;;###autoload
(defun nnus-mime-view-part-as-charset (&optional charset)
  "View the MIME part under point decoded using CHARSET (`C')."
  (interactive
   (list (nnus-article--read-charset "View part with charset: ")))
  (let* ((pair (nnus-article--part-at-point))
         (cs (string-trim (or charset ""))))
    (when (string-empty-p cs)
      (user-error "Charset must not be empty"))
    (nnus-article--inline-part-internal
     (nth 0 pair) (nth 1 pair) "charset" :charset cs t)))

;;;###autoload
(defun nnus-mime-action-on-part (&optional action)
  "Prompt for ACTION and apply it to the MIME part under point (`.')."
  (interactive
   (list (completing-read
          "Action on MIME part: "
          '("save" "inline" "copy" "pipe" "view-internally"
            "view-externally" "view-as-type" "view-as-charset"
            "save-and-strip")
          nil t)))
  (pcase action
    ("save" (call-interactively #'nnus-mime-save-part))
    ("inline" (call-interactively #'nnus-mime-inline-part))
    ("copy" (call-interactively #'nnus-mime-copy-part))
    ("pipe" (call-interactively #'nnus-mime-pipe-part))
    ("view-internally"
     (call-interactively #'nnus-mime-view-part-internally))
    ("view-externally"
     (call-interactively #'nnus-mime-view-part-externally))
    ("view-as-type"
     (call-interactively #'nnus-mime-view-part-as-type))
    ("view-as-charset"
     (call-interactively #'nnus-mime-view-part-as-charset))
    ("save-and-strip"
     (call-interactively #'nnus-mime-save-part-and-strip))
    (_ (user-error "Unknown MIME action: %s" action))))

;;;###autoload
(defun nnus-mime-button-menu (event)
  "Pop up a context menu of MIME actions at mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (select-window win)
      (when (integerp pos)
        (goto-char pos)))
    (let ((choice
           (x-popup-menu
            event
            '("MIME Part"
              ("Actions"
               ("Save part (o)" . nnus-mime-save-part)
               ("Inline / Toggle (i)" . nnus-mime-inline-part)
               ("Copy to buffer (c)" . nnus-mime-copy-part)
               ("Pipe to command (|)" . nnus-mime-pipe-part)
               ("View internally (E)" . nnus-mime-view-part-internally)
               ("View externally (e)" . nnus-mime-view-part-externally)
               ("View as type (t)" . nnus-mime-view-part-as-type)
               ("View as charset (C)" . nnus-mime-view-part-as-charset)
               ("Save and strip (C-o)"
                . nnus-mime-save-part-and-strip))))))
      (when (commandp choice)
        (call-interactively choice)))))

;; Summary / Article numbered part commands (`b`, `K *`, `W M b`).

;;;###autoload
(defun nnus-article-view-part (&optional n)
  "View or toggle MIME part N (`b`, `K v`, `W M b').
When N is non-nil, toggle that numbered part.  When N is nil, toggle
the part under point if on a MIME button, or toggle all attachment
parts in the displayed article."
  (interactive "P")
  (if n
      (let* ((num (prefix-numeric-value n))
             (pair (nnus-article--ensure-part-context num)))
        (nnus-article--toggle-view-part (nth 0 pair) (nth 1 pair)))
    (let* ((pair (nnus-article--ensure-part-context nil))
           (ctx (nth 0 pair))
           (abuf (nth 1 ctx)))
      (with-current-buffer abuf
        (let ((atts (seq-filter
                     (lambda (p)
                       (equal (plist-get p :kind) "attachment"))
                     nnus-article--parts)))
          (cond
           ((get-text-property (point) 'nnus-part-id)
            (nnus-article--toggle-view-part ctx (nth 1 pair)))
           (atts
            (let ((all-inlined
                   (seq-every-p
                    (lambda (p)
                      (assq (plist-get p :id)
                            nnus-article--inlined-parts))
                    atts)))
              (dolist (p atts)
                (if all-inlined
                    (nnus-article--inline-part-internal ctx p)
                  (nnus-article--inline-part-internal
                   ctx p "inline" nil nil t)))))
           (t
            (nnus-article--toggle-view-part ctx (nth 1 pair)))))))))

;;;###autoload
(defun nnus-article-jump-to-part (n)
  "Jump point in `*nnus-article*' to MIME part N (`K j')."
  (interactive "p")
  (let* ((pair (nnus-article--ensure-part-context n))
         (ctx (nth 0 pair))
         (abuf (nth 1 ctx))
         (pid (plist-get (nth 1 pair) :id))
         (awin (or (get-buffer-window abuf t)
                   (nnus-window--display-in-role abuf nil))))
    (when (window-live-p awin)
      (select-window awin))
    (with-current-buffer abuf
      (let ((pos (text-property-any
                  (point-min) (point-max) 'nnus-part-id pid)))
        (unless pos
          (user-error "MIME part #%d is not displayed" pid))
        (goto-char pos)
        (when (window-live-p awin)
          (set-window-point awin pos))
        (message "Jumped to MIME part #%d" pid)
        pos))))

;;;###autoload
(defun nnus-article-save-part (n &optional filename)
  "Save MIME part N to FILENAME (`K o')."
  (interactive "p")
  (let ((pair (nnus-article--ensure-part-context n)))
    (nnus-article--save-part-internal
     (nth 0 pair) (nth 1 pair) filename)))

;;;###autoload
(defun nnus-article-save-part-and-strip (n)
  "Save MIME part N and replace it with an external body (`K O').
Refuses stripping on read-only NNTP groups."
  (interactive "p")
  (let ((_pair (nnus-article--ensure-part-context n)))
    (unless (nnus-article--group-supports-strip-p)
      (user-error
       "The current group does not support deleting of parts"))))

;;;###autoload
(defun nnus-article-copy-part (n)
  "Copy MIME part N into a dedicated buffer (`K c')."
  (interactive "p")
  (let ((pair (nnus-article--ensure-part-context n)))
    (nnus-article--copy-part-internal (nth 0 pair) (nth 1 pair))))

;;;###autoload
(defun nnus-article-inline-part (n)
  "Toggle inlining MIME part N inside `*nnus-article*' (`K i')."
  (interactive "p")
  (let ((pair (nnus-article--ensure-part-context n)))
    (nnus-article--inline-part-internal (nth 0 pair) (nth 1 pair))))

;;;###autoload
(defun nnus-article-view-part-externally (n)
  "View MIME part N using an external viewer (`K e')."
  (interactive "p")
  (let ((pair (nnus-article--ensure-part-context n)))
    (nnus-article--view-part-externally-internal
     (nth 0 pair) (nth 1 pair))))

;;;###autoload
(defun nnus-article-view-part-as-type (n &optional mime-type)
  "Choose MIME-TYPE and view MIME part N as that type (`K t')."
  (interactive
   (list (prefix-numeric-value current-prefix-arg)
         (completing-read
          "View part as MIME type: "
          nnus-article--common-mime-types nil nil)))
  (let* ((pair (nnus-article--ensure-part-context n))
         (ty (string-trim (or mime-type ""))))
    (when (string-empty-p ty)
      (user-error "MIME type must not be empty"))
    (nnus-article--inline-part-internal
     (nth 0 pair) (nth 1 pair) "as-type" :mime ty t)))

;;;###autoload
(defun nnus-article-view-part-as-charset (n &optional charset)
  "View MIME part N decoded using explicit CHARSET (`K C')."
  (interactive
   (list (prefix-numeric-value current-prefix-arg)
         (nnus-article--read-charset "View part with charset: ")))
  (let* ((pair (nnus-article--ensure-part-context n))
         (cs (string-trim (or charset ""))))
    (when (string-empty-p cs)
      (user-error "Charset must not be empty"))
    (nnus-article--inline-part-internal
     (nth 0 pair) (nth 1 pair) "charset" :charset cs t)))

;;;###autoload
(defun nnus-article-pipe-part (n &optional command)
  "Pipe MIME part N to shell COMMAND (`K |')."
  (interactive "p")
  (let ((pair (nnus-article--ensure-part-context n)))
    (nnus-article--pipe-part-internal
     (nth 0 pair) (nth 1 pair) command)))

;;;###autoload
(defun nnus-article-browse-html-article (&optional arg)
  "View `text/html' parts of this article in a WWW browser (`K H').
Stages HTML and `cid:' inline images under `$XDG_RUNTIME_DIR', never
falling back to `/tmp'.  Headers are prepended unless ARG is non-nil."
  (interactive "P")
  (let* ((ctx (nnus-article--wash-context))
         (reply
          (condition-case err
              (nnus-article--call-part-rpc
               ctx "browse-html"
               :include_headers (if arg :false t))
            (nnus-ipc-rpc-error
             (let ((code (nth 1 err))
                   (msg (or (nth 2 err) "browse-html failed")))
               (if (equal code "not_found")
                   (user-error "No HTML part in current article")
                 (user-error "%s" msg))))))
         (res (car reply))
         (file (plist-get res :file)))
    (unless (and (stringp file) (file-readable-p file))
      (user-error "Staged HTML file unavailable"))
    (let ((url (concat "file://" file)))
      (browse-url url)
      (message "Opened staged HTML (%s)" url)
      url)))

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
                          nnus-article--parts)))
      (unless (and part (member (plist-get part :kind)
                                '("diff" "code" "raw")))
        (user-error "Current block is not a diff or code block"))
      (plist-put part :code-wrapped
                 (not (plist-get part :code-wrapped)))
      (nnus-article--refresh-buffer (current-buffer) t))))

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
        (sum (or nnus-article--summary
                 (get-buffer nnus-summary-buffer-name))))
    (unless mid
      (user-error "No references around point"))
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (with-current-buffer sum
      (nnus-summary-refer-article mid))))

(defun nnus-article-show-summary ()
  "Select the paired `*nnus-summary*' window from `*nnus-article*'."
  (interactive)
  (let ((sum (or nnus-article--summary
                 (get-buffer nnus-summary-buffer-name))))
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (let ((win (or (get-buffer-window sum t)
                   (nnus-window--display-in-role sum nil))))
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
  (when (buffer-live-p nnus-article--wrap-scratch)
    (kill-buffer nnus-article--wrap-scratch))
  (setq nnus-article--wrap-scratch nil))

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

(defun nnus-article-install-delegation ()
  "Install Summary first-event delegation into `nnus-article-mode-map'.
Scans only `nnus-summary-mode-map' own bindings via
`map-keymap-internal' (parents excluded), skipping Article own keys,
digits, `-', `remap', mouse/touch events, and `C-c'/`C-x'/`C-h'.
Expands `ESC' into individual Meta keys so global `M-x' and `M-:'
remain reachable while overriding inherited `special-mode-map' keys."
  (when (and (boundp 'nnus-summary-mode-map)
             (boundp 'nnus-article-mode-map))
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
       nnus-summary-mode-map)
      (keymap-set nnus-article-mode-map
                  "<remap> <self-insert-command>"
                  #'nnus-article-read-summary-keys))))

(nnus-article-install-delegation)

;;;###autoload
(define-derived-mode nnus-article-mode textui-mode "nnus-Art"
  "Major mode for reading articles in `*nnus-article*'."
  (buffer-disable-undo)
  (setq-local truncate-lines nnus-article-truncate-lines)
  (setq-local cursor-type 'bar)
  (setq-local nnus-article--headers-mode
              (if nnus-article-verbose-headers 'all 'standard))
  (setq-local nnus-article--emphasis-p nnus-article-emphasize)
  (setq-local nnus-article--buttonize-body
              nnus-article-display-buttonized)
  (add-hook 'kill-buffer-hook #'nnus-article--on-kill nil t))

(provide 'nnus-article)
;;; nnus-article.el ends here
