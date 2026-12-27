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
(declare-function nnus-summary--apply-article-selection
                  "nnus-summary" (aid res))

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

(defvar nnus-article-buffer-name "*nnus-article*"
  "Name of the nnus Article buffer.")

(defvar nnus-article--url-regexp
  (concat
   "\\(\\(?:https?\\|ftp\\|news\\|nntp\\)://"
   "[^] \t\n\r<>\"'()[{}]+\\|"
   "mailto:[^] \t\n\r<>\"'()[{}]+\\)")
  "Regexp matching clickable URLs inside article prose.")

(defvar nnus-article--own-keys
  '("SPC" "S-SPC" "DEL" "<delete>" "h" "s" "?" "<" ">"
    "TAB" "<backtab>" "RET" "<mouse-2>"
    "C-c C-b" "C-c TAB" "C-h k" "C-h c" "C-h b")
  "Article buffer keys kept local and never delegated to Summary.")

;;;; Buffer-local Article state

(defvar-local nnus-article--summary nil
  "Paired `*nnus-summary*' buffer for this article buffer.")

(defvar-local nnus-article--aid nil
  "Global article ID (`aid') currently displayed, or nil.")

(defvar-local nnus-article--state 0
  "Storage residency state of the displayed article.")

(defvar-local nnus-article--headers-mode 'standard
  "Active header visibility mode (`standard' or `all').")

(defvar-local nnus-article--raw-mode nil
  "Non-nil when displaying raw RFC 5322 source.")

(defvar-local nnus-article--charset nil
  "Explicit charset override string for the current display, or nil.")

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

(defun nnus-article--buttonize-urls (from to)
  "Turn URLs in buffer range FROM..TO into clickable buttons."
  (save-excursion
    (goto-char from)
    (while (re-search-forward nnus-article--url-regexp to t)
      (let* ((beg (match-beginning 1))
             (end (nnus-article--trim-url-trailing (match-end 1)))
             (url (buffer-substring-no-properties beg end)))
        (when (> end beg)
          (unless (member url nnus-article--urls)
            (push url nnus-article--urls))
          (when nnus-article-display-buttonized
            (make-text-button beg end
                              :type 'nnus-article-url
                              'nnus-url url)))))))

(defun nnus-article-collect-urls ()
  "Return the ordered list of URLs collected from `*nnus-article*'."
  (let ((buf (get-buffer nnus-article-buffer-name)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (reverse nnus-article--urls)))))

;;;; Top-level flat TextUI custom block widgets

(defun nnus-article--block-delete (widget)
  "Clean up markers owned by Article block WIDGET."
  (dolist (key '(:from :to))
    (let ((marker (widget-get widget key)))
      (when (markerp marker)
        (set-marker marker nil)))))

(defun nnus-article--block-attach (widget from to)
  "Attach Article block WIDGET to buffer span FROM..TO."
  (widget-put widget :from (copy-marker from))
  (widget-put widget :to (copy-marker to))
  (widget-put widget :delete #'nnus-article--block-delete))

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
             (val (if (vectorp pair) (aref pair 1) (cdr pair)))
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
  (nnus-article--block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (sp nnus-article--pending-header-spans)
      (let ((p0 (+ from (nth 0 sp)))
            (pn (+ from (nth 1 sp)))
            (p1 (+ from (nth 2 sp)))
            (vface (nth 3 sp)))
        (when (< p0 pn)
          (put-text-property p0 pn 'face 'nnus-article-header-name))
        (when (< pn p1)
          (put-text-property pn p1 'face vface))))
    (setq nnus-article--pending-header-spans nil)))

(define-widget 'nnus-article-headers 'default
  "Top-level block widget rendering RFC 5322 article headers."
  :textui-layout #'nnus-article--headers-layout
  :textui-attach #'nnus-article--headers-attach)

(defun nnus-article--quote-face (depth)
  "Return the quote face corresponding to nesting DEPTH."
  (cond
   ((or (null depth) (<= depth 1)) 'nnus-article-quote-1)
   ((= depth 2) 'nnus-article-quote-2)
   (t 'nnus-article-quote-3)))

(defun nnus-article--part-face (kind depth)
  "Return the body face for decoded part KIND and quote DEPTH."
  (pcase kind
    ("quote" (nnus-article--quote-face depth))
    ("signature" 'nnus-article-signature)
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
                            nnus-article-display-buttonized)
                       "[- fold]\n"
                     "")))
        (concat head wrapped
                (if (string-suffix-p "\n" wrapped) "" "\n"))))))

(defun nnus-article--prose-attach (widget from to)
  "Attach prose block WIDGET to FROM..TO with faces and buttons."
  (nnus-article--block-attach widget from to)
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
                   nnus-article-display-buttonized
                   (< (+ from 8) to))
          (make-text-button from (+ from 8)
                            :type 'nnus-article-fold
                            'nnus-part-id pid)
          (setq body-from (min to (+ from 9))))
        (when (< body-from to)
          (put-text-property body-from to 'face face)
          (nnus-article--buttonize-urls body-from to))))))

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
  (nnus-article--block-attach widget from to)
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

(defun nnus-article--attachment-layout (widget width)
  "Format an attachment summary line for WIDGET within WIDTH columns."
  (let* ((part (widget-get widget :part))
         (pid (or (plist-get part :id) 0))
         (name (or (plist-get part :name) "unnamed"))
         (mime (or (plist-get part :mime) "application/octet-stream"))
         (bytes (or (plist-get part :bytes) 0))
         (line (format "[Attachment #%d: %s (%s, %d bytes)]"
                       pid name mime bytes)))
    (concat (nnus-wrap-text line (max 24 (1- (or width 72)))) "\n")))

(defun nnus-article--attachment-attach (widget from to)
  "Attach attachment summary WIDGET to FROM..TO."
  (nnus-article--block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (pid (plist-get (widget-get widget :part) :id)))
    (set-text-properties
     from to
     (list 'nnus-part-id pid
           'face 'nnus-article-attachment
           'read-only t
           'front-sticky t))))

(define-widget 'nnus-article-attachment 'default
  "Top-level block widget for MIME attachment summaries."
  :textui-layout #'nnus-article--attachment-layout
  :textui-attach #'nnus-article--attachment-attach)

(defun nnus-article--sep-layout (_widget _width)
  "Emit a single blank separator line between article blocks."
  "\n")

(defun nnus-article--sep-attach (widget from to)
  "Attach blank separator WIDGET to FROM..TO."
  (nnus-article--block-attach widget from to)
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
      (let ((first t))
        (dolist (part nnus-article--parts)
          (unless first
            (push (list :type 'nnus-article-sep) items))
          (setq first nil)
          (push (nnus-article--part-widget part) items))))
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

(defun nnus-article--decode-parts (raw-parts blob raw-mode)
  "Materialize wire RAW-PARTS and BLOB into display part plists.
When RAW-MODE is non-nil, tag text parts as verbatim raw source."
  (let ((out nil))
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
                                 nnus-article-fold-quotes)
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
    (buf summary-buf aid res blob headers-mode raw-mode charset)
  "Apply `article.get' RES and BLOB for AID into BUF and SUMMARY-BUF.
Records HEADERS-MODE, RAW-MODE, and CHARSET on BUF and refreshes."
  (when (buffer-live-p summary-buf)
    (with-current-buffer summary-buf
      (when (fboundp 'nnus-summary--apply-article-selection)
        (nnus-summary--apply-article-selection aid res))))
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (setq nnus-article--summary summary-buf
            nnus-article--aid aid
            nnus-article--state (or (plist-get res :state) 2)
            nnus-article--headers-mode headers-mode
            nnus-article--raw-mode (and raw-mode t)
            nnus-article--charset charset
            nnus-article--headers
            (append (or (plist-get res :headers) []) nil)
            nnus-article--parts
            (nnus-article--decode-parts
             (or (plist-get res :parts) []) blob raw-mode)
            nnus-article--status nil)
      (nnus-article--refresh-buffer buf nil))))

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
                 charset quote-fold fetched-p sync subject on-ready)
  "Fetch and render article AID into `*nnus-article*' for SUMMARY-BUF.
SELECT marks the article read/seen in VIEW or GROUP (preserving
protected marks).  HEADERS is `standard' or `all'; RAW displays raw
RFC 5322 source; CHARSET overrides MIME charset decoding.  When
FETCHED-P or SYNC is non-nil (or `nnus-remote-wait-policy' waits),
use the synchronous fast path; otherwise fetch asynchronously without
blocking Emacs.  Optional ON-READY is called with the article buffer
once rendering succeeds."
  (let* ((buf (nnus-article--ensure-buffer summary-buf))
         (eff-headers
          (or headers
              (with-current-buffer buf nnus-article--headers-mode)
              'standard))
         (eff-qf (if (null quote-fold)
                     nnus-article-fold-quotes
                   (not (eq quote-fold :false))))
         (params (list :aid aid
                       :headers (if (eq eff-headers 'all)
                                    "all"
                                  "standard")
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
               eff-headers raw charset)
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
            eff-headers raw charset)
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
      'pending)))

(defun nnus-article-close ()
  "Close `*nnus-article*' and remove its dedicated role window."
  (let ((awin (nnus-window-find-role 'article))
        (abuf (get-buffer nnus-article-buffer-name)))
    (when (and (window-live-p awin)
               (> (length (window-list nil 'no-minibuf)) 1))
      (delete-window awin))
    (when (buffer-live-p abuf)
      (kill-buffer abuf))))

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
  (when (boundp 'nnus-summary-mode-map)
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
  (add-hook 'kill-buffer-hook #'nnus-article--on-kill nil t))

(provide 'nnus-article)
;;; nnus-article.el ends here
