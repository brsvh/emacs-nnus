;;; nnus-article-widgets.el --- TextUI block widgets for nnus-article -*- lexical-binding: t; -*-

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

;; Top-level flat `yibie/textui' custom block widgets, inline URL/MID/
;; fold/action buttonization, sticky header-line assembly, and frame
;; layout for `*nnus-article*'.
;;
;; Depends one-way on `nnus-article-view', `nnus-article-format', and
;; `nnus-article-html'.

;;; Code:

(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'nnus-article-format)
(require 'nnus-article-html)
(require 'nnus-article-view)
(require 'nnus-faces)
(require 'nnus-mime)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(defvar nnus-article--url-regexp
  (concat
   "\\(\\(?:https?\\|ftp\\|news\\|nntp\\)://"
   "[^] \t\n\r<>\"'()[{}]+\\|"
   "mailto:[^] \t\n\r<>\"'()[{}]+\\)")
  "Regexp matching clickable URLs inside article prose.")

(defvar nnus-article--email-regexp
  "\\([[:alnum:]._%+-]+@[[:alnum:].-]+\\.[[:alpha:]]\\{2,\\}\\)"
  "Regexp matching email addresses buttonized in article headers.")

(defvar nnus-article--mid-regexp
  "<\\([^ \t\n\r<>@]+@[^ \t\n\r<>@]+\\)>"
  "Regexp matching `<id@host>' Message-ID references in article text.")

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

;;;; URL, Message-ID, action, and fold buttons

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

(defun nnus-article--mid-action (button)
  "Refer to the Message-ID stored on BUTTON via `nnus-article-refer-handler'."
  (let ((mid (button-get button 'nnus-mid)))
    (unless (and (stringp mid) (not (string-empty-p mid)))
      (user-error "No Message-ID on button"))
    (unless (functionp nnus-article-refer-handler)
      (user-error "Message-ID referral handler is not configured"))
    (funcall nnus-article-refer-handler mid)))

(define-button-type 'nnus-article-mid
  'face 'nnus-article-mid-button
  'follow-link t
  'action #'nnus-article--mid-action
  'help-echo "RET or mouse-2: fetch referenced article")

(defun nnus-article--action-btn-run (button)
  "Dispatch inline toolbar or banner action stored on BUTTON."
  (when (functionp nnus-article-action-handler)
    (funcall nnus-article-action-handler button)))

(define-button-type 'nnus-article-action
  'follow-link t
  'action #'nnus-article--action-btn-run
  'help-echo "RET or mouse-2: run article view action")

(defun nnus-article--fold-action (button)
  "Toggle collapsed state for the part referenced by BUTTON."
  (let ((part-id (button-get button 'nnus-part-id)))
    (when part-id
      (let ((part (seq-find (lambda (p)
                              (eql (plist-get p :id) part-id))
                            (nnus-article-state-parts
                             (nnus-article-doc)))))
        (when part
          (plist-put part :collapsed
                     (not (plist-get part :collapsed)))
          (nnus-article-refresh (current-buffer) t))))))

(define-button-type 'nnus-article-fold
  'face 'nnus-article-fold
  'follow-link t
  'action #'nnus-article--fold-action
  'help-echo "RET or mouse-2: toggle folded block")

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
             (url (buffer-substring-no-properties beg end))
             (doc (nnus-article-doc)))
        (when (> end beg)
          (unless (member url (nnus-article-state-urls doc))
            (push url (nnus-article-state-urls doc)))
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
             (addr (buffer-substring-no-properties beg end))
             (doc (nnus-article-doc)))
        (when (and (> end beg)
                   (not (button-at beg))
                   (not (button-at (1- end))))
          (let ((url (concat "mailto:" addr)))
            (unless (member url (nnus-article-state-urls doc))
              (push url (nnus-article-state-urls doc)))
            (make-text-button beg end
                              :type 'nnus-article-url
                              'nnus-url url)))))))

(defun nnus-article--buttonize-mids (from to &optional header-only-refs)
  "Turn `<id@host>' references in FROM..TO into referral buttons.
When HEADER-ONLY-REFS is non-nil, only buttonize lines belonging to
`References:', `In-Reply-To:', or `Message-ID:' headers so sender
email addresses in `From:'/`To:' stay distinct."
  (save-excursion
    (goto-char from)
    (while (re-search-forward nnus-article--mid-regexp to t)
      (let* ((beg (match-beginning 0))
             (end (match-end 0))
             (mid (buffer-substring-no-properties beg end))
             (ok (or (not header-only-refs)
                     (save-excursion
                       (beginning-of-line)
                       (let ((case-fold-search t))
                         (looking-at-p
                          "[ \t]*\\(?:References\\|In-Reply-To\\|Message-ID\\):"))))))
        (when (and ok (> end beg)
                   (not (button-at beg))
                   (not (button-at (1- end))))
          (make-text-button beg end
                            :type 'nnus-article-mid
                            'nnus-mid mid))))))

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

;;;; Top-level flat TextUI custom block widgets

(defun nnus-article--buttonize-link-headers (from to)
  "Buttonize URLs in feed and archive headers within FROM..TO."
  (save-excursion
    (goto-char from)
    (let ((case-fold-search t))
      (while (< (point) to)
        (let ((bol (point))
              (eol (min to (line-end-position))))
          (when (looking-at-p
                 "[ \t]*\\(?:X-Nnus-Feed-Link\\|Archived-At\\|List-Archive\\):")
            (nnus-article--buttonize-urls bol eol t))
          (forward-line 1))))))

(defun nnus-article--put-layout-meta (key val)
  "Store layout metadata VAL under KEY on the active article state."
  (let* ((doc (nnus-article-doc))
         (tbl (or (nnus-article-state-layout-meta doc)
                  (setf (nnus-article-state-layout-meta doc)
                        (make-hash-table :test 'equal)))))
    (puthash key val tbl)))

(defun nnus-article--get-layout-meta (key)
  "Retrieve layout metadata for KEY from the active article state."
  (let ((tbl (nnus-article-state-layout-meta (nnus-article-doc))))
    (and (hash-table-p tbl) (gethash key tbl))))

(defun nnus-article--headers-layout (widget width)
  "Format RFC 5322 headers for WIDGET wrapped to WIDTH columns."
  (let* ((doc (nnus-article-doc))
         (headers (widget-get widget :headers))
         (sctx (nnus-article-summary-context
                (nnus-article-summary) (nnus-article-current-aid)))
         (parts (nnus-article-state-parts doc))
         (enc-cnt (cl-count-if
                   (lambda (p)
                     (let ((m (or (plist-get p :mime) "")))
                       (or (string-prefix-p "audio/" m)
                           (string-prefix-p "video/" m))))
                   parts))
         (ctx-line
          (nnus-article-format-context-line
           (list :thread (nnus-article-state-thread-info doc)
                 :xref (nnus-article-state-xref doc)
                 :server-kind (plist-get sctx :server-kind)
                 :group-name (plist-get sctx :group-name)
                 :enclosures enc-cnt
                 :revisions (nnus-article-state-revisions doc)
                 :fetched-remote (nnus-article-state-fetched-remote doc)
                 :gstyle (nnus-render-effective-glyph-style))))
         (res
          (nnus-article-format-headers
           (list :headers headers
                 :width (max 24 (or width 72))
                 :style nnus-article-header-style
                 :all-p (or (eq (nnus-article-state-headers-mode doc)
                                'all)
                            (nnus-article-state-raw-mode doc))
                 :highlight-p (nnus-article-highlight-headers-p)
                 :date-user-p (nnus-article-state-date-user-p doc)
                 :date-epoch (nnus-article-state-date-epoch doc)
                 :date-user-format nnus-article-date-user-format
                 :visible-headers nnus-article-visible-headers
                 :boring-headers nnus-article-boring-headers
                 :context-line ctx-line
                 :gstyle (nnus-render-effective-glyph-style)
                 :graphic-p (display-graphic-p)))))
    (nnus-article--put-layout-meta 'headers (plist-get res :header-end))
    (plist-get res :text)))

(defun nnus-article--headers-attach (widget from to)
  "Attach header block WIDGET to FROM..TO and wire header buttons."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (hdr-end (min to (+ from (or (nnus-article--get-layout-meta
                                       'headers)
                                      (- to from))))))
    (add-text-properties from to '(read-only t front-sticky t))
    (nnus-article--buttonize-link-headers from hdr-end)
    (nnus-article--buttonize-mids from hdr-end t)
    (when (nnus-article-state-buttonize-headers (nnus-article-doc))
      (nnus-article--buttonize-urls from hdr-end t)
      (nnus-article--buttonize-emails from hdr-end))))

(define-widget 'nnus-article-headers 'default
  "Top-level block widget rendering RFC 5322 article headers."
  :textui-layout #'nnus-article--headers-layout
  :textui-attach #'nnus-article--headers-attach)

(defun nnus-article--banner-layout (widget width)
  "Format soft-wrapped banner WIDGET within WIDTH columns."
  (let* ((txt (or (widget-get widget :text) ""))
         (res (nnus-article-format-banner
               (or (widget-get widget :kind) 'warning)
               txt
               (max 24 (or width 72))
               (nnus-render-effective-glyph-style)
               (display-graphic-p)
               (widget-get widget :actions))))
    (nnus-article--put-layout-meta
     (cons 'banner txt) (plist-get res :buttons))
    (plist-get res :text)))

(defun nnus-article--banner-attach (widget from to)
  "Attach soft-wrapped banner WIDGET to FROM..TO and wire actions."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t)
        (txt (or (widget-get widget :text) "")))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (btn (nnus-article--get-layout-meta (cons 'banner txt)))
      (let ((p0 (+ from (nth 0 btn)))
            (p1 (+ from (nth 1 btn)))
            (prop (nth 2 btn))
            (val (nth 3 btn)))
        (when (< p0 p1)
          (make-text-button p0 p1
                            :type 'nnus-article-action
                            prop val))))))

(define-widget 'nnus-article-banner 'default
  "Top-level block widget for soft-wrapped notice and warning banners."
  :textui-layout #'nnus-article--banner-layout
  :textui-attach #'nnus-article--banner-attach)

(defun nnus-article--header-attachments-layout (widget width)
  "Format clickable attachment summary pill buttons for WIDGET at WIDTH."
  (let* ((atts (widget-get widget :attachments))
         (res (nnus-article-format-attachment-pills
               atts (max 24 (or width 72))
               (nnus-render-effective-glyph-style)
               (display-graphic-p))))
    (nnus-article--put-layout-meta 'att-pills (plist-get res :spans))
    (plist-get res :text)))

(defun nnus-article--header-attachments-attach (widget from to)
  "Attach header attachment summary WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (add-text-properties from to '(read-only t front-sticky t))
    (dolist (sp (nnus-article--get-layout-meta 'att-pills))
      (let ((p0 (+ from (nth 0 sp)))
            (p1 (+ from (nth 1 sp)))
            (pid (nth 2 sp)))
        (when (< p0 p1)
          (make-text-button p0 p1
                            :type 'nnus-article-part-jump
                            'nnus-jump-part-id pid))))))

(define-widget 'nnus-article-header-attachments 'default
  "Top-level block widget listing attachment jump buttons in header."
  :textui-layout #'nnus-article--header-attachments-layout
  :textui-attach #'nnus-article--header-attachments-attach)

(defun nnus-article--prose-layout (widget width)
  "Soft-wrap prose, quote, or signature WIDGET to WIDTH columns."
  (let* ((doc (nnus-article-doc))
         (part (widget-get widget :part))
         (res (nnus-article-format-prose
               part
               (list :width (max 24 (or width 72))
                     :max-prose-width nnus-article-max-prose-width
                     :quote-bar nnus-article-quote-bar
                     :gstyle (nnus-render-effective-glyph-style)
                     :graphic-p (display-graphic-p)
                     :highlight-citation
                     (nnus-article-highlight-citation-p)
                     :highlight-signature
                     (nnus-article-highlight-signature-p)
                     :proportional-fonts nnus-article-proportional-fonts
                     :buttonize-body
                     (nnus-article-state-buttonize-body doc)
                     :attribution-author
                     (widget-get widget :attribution-author)
                     :next-is-quote (widget-get widget :next-is-quote)))))
    (nnus-article--put-layout-meta
     (cons 'prose (plist-get part :id)) res)
    (plist-get res :text)))

(defun nnus-article--prose-attach (widget from to)
  "Attach prose block WIDGET to FROM..TO with fold, URL, and MID buttons."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (doc (nnus-article-doc))
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (meta (nnus-article--get-layout-meta (cons 'prose pid)))
         (collapsed (plist-get part :collapsed))
         (fbeg (plist-get meta :fold-beg))
         (fend (plist-get meta :fold-end))
         (bstart (or (plist-get meta :body-start) 0)))
    (add-text-properties
     from to
     (list 'nnus-part-id pid 'read-only t 'front-sticky t))
    (when (and (integerp fbeg) (integerp fend) (< fbeg fend))
      (make-text-button (+ from fbeg) (min to (+ from fend))
                        :type 'nnus-article-fold
                        'nnus-part-id pid))
    (unless collapsed
      (let ((body-from (min to (+ from bstart))))
        (when (< body-from to)
          (nnus-article--buttonize-urls
           body-from to (nnus-article-state-buttonize-body doc))
          (when (nnus-article-state-buttonize-body doc)
            (nnus-article--buttonize-mids body-from to nil))
          (when (nnus-article-state-emphasis-p doc)
            (nnus-article--apply-emphasis body-from to)))))))

(define-widget 'nnus-article-prose 'default
  "Top-level block widget for soft-wrapped prose, quotes, and sigs."
  :textui-layout #'nnus-article--prose-layout
  :textui-attach #'nnus-article--prose-attach)

(defun nnus-article--verbatim-layout (widget width)
  "Lay out verbatim diff, code, or raw WIDGET at column WIDTH."
  (let* ((part (widget-get widget :part))
         (res (nnus-article-format-verbatim
               part
               (list :width (max 24 (or width 72))
                     :max-diff-fontify-lines
                     nnus-article-max-diff-fontify-lines
                     :gstyle (nnus-render-effective-glyph-style)
                     :graphic-p (display-graphic-p)))))
    (nnus-article--put-layout-meta
     (cons 'verbatim (plist-get part :id)) res)
    (plist-get res :text)))

(defun nnus-article--verbatim-attach (widget from to)
  "Attach diff, code, or raw block WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (meta (nnus-article--get-layout-meta (cons 'verbatim pid)))
         (fbeg (plist-get meta :fold-beg))
         (fend (plist-get meta :fold-end)))
    (add-text-properties
     from to
     (list 'nnus-part-id pid 'read-only t 'front-sticky t))
    (when (and (integerp fbeg) (integerp fend) (< fbeg fend))
      (make-text-button (+ from fbeg) (min to (+ from fend))
                        :type 'nnus-article-fold
                        'nnus-part-id pid))))

(define-widget 'nnus-article-verbatim 'default
  "Top-level block widget for raw diffs, code blocks, and raw source."
  :textui-layout #'nnus-article--verbatim-layout
  :textui-attach #'nnus-article--verbatim-attach)

(defun nnus-article--html-layout-prefix
    (bar priv embed-notice w gstyle graphic-p)
  "Assemble HTML switcher BAR, privacy banner PRIV, and EMBED-NOTICE.
Formats banners for W columns using GSTYLE and GRAPHIC-P, returning
`(:chunks :buttons :off :body-off)'."
  (let ((chunks nil)
        (buttons nil)
        (off 0)
        (body-off 0))
    (let ((btxt (plist-get bar :text)))
      (dolist (btn (plist-get bar :buttons))
        (push (list (+ off (nth 0 btn)) (+ off (nth 1 btn))
                    (nth 2 btn) (nth 3 btn))
              buttons))
      (push btxt chunks)
      (setq off (+ off (length btxt))))
    (when priv
      (let ((ptxt (plist-get priv :text)))
        (dolist (btn (plist-get priv :buttons))
          (push (list (+ off (nth 0 btn)) (+ off (nth 1 btn))
                      (nth 2 btn) (nth 3 btn))
                buttons))
        (push ptxt chunks)
        (setq off (+ off (length ptxt)))))
    (let ((gap (nnus-article-format-pad-line 0.18 graphic-p)))
      (when (> (length gap) 0)
        (push gap chunks)
        (setq off (+ off (length gap)))))
    (setq body-off off)
    (when (and (stringp embed-notice)
               (not (string-empty-p embed-notice)))
      (let* ((nb (nnus-article-format-banner
                  'warning embed-notice w gstyle graphic-p nil))
             (ntxt (plist-get nb :text)))
        (push ntxt chunks)
        (setq off (+ off (length ntxt))
              body-off off)))
    (list :chunks chunks
          :buttons buttons
          :off off
          :body-off body-off)))

(defun nnus-article--html-layout-body
    (eff part embed embed-notice block-rem w gstyle graphic-p doc off)
  "Format HTML body for renderer EFF and PART starting at offset OFF.
Uses EMBED, EMBED-NOTICE, BLOCK-REM, width W, GSTYLE, GRAPHIC-P, and
DOC.  Returns `(:chunks :xw-anchor :xw-fbeg :xw-fend)'."
  (let ((chunks nil)
        (xw-anchor nil)
        (xw-fbeg nil)
        (xw-fend nil))
    (cond
     ((and (eq eff 'webkit) embed (not embed-notice)
           (or (stringp (plist-get embed :html))
               (stringp (plist-get embed :file))))
      (let ((prefix (propertize " " 'face 'default
                                'read-only t 'front-sticky t))
            (anchor (propertize " " 'read-only t 'front-sticky t))
            (nl (propertize "\n" 'read-only t 'front-sticky t))
            (ft (propertize "  loading HTML..."
                            'face 'nnus-ui-muted
                            'read-only t 'front-sticky t)))
        (push prefix chunks)
        (setq off (+ off (length prefix))
              xw-anchor off)
        (push anchor chunks)
        (setq off (+ off (length anchor)))
        (push nl chunks)
        (setq off (+ off (length nl))
              xw-fbeg off)
        (push ft chunks)
        (setq off (+ off (length ft))
              xw-fend off)
        (push nl chunks)))
     ((and (eq eff 'shr) embed (stringp (plist-get embed :html)))
      (push (nnus-article-html-render-shr
             (plist-get embed :html)
             w (not block-rem)
             nnus-article-proportional-fonts)
            chunks))
     ((eq eff 'source)
      (let ((v (nnus-article-format-verbatim
                part (list :width w
                           :max-diff-fontify-lines
                           nnus-article-max-diff-fontify-lines
                           :gstyle gstyle
                           :graphic-p graphic-p))))
        (push (plist-get v :text) chunks)))
     (t
      (let ((p (nnus-article-format-prose
                part (list :width w
                           :max-prose-width nnus-article-max-prose-width
                           :quote-bar nnus-article-quote-bar
                           :gstyle gstyle
                           :graphic-p graphic-p
                           :highlight-citation
                           (nnus-article-highlight-citation-p)
                           :highlight-signature
                           (nnus-article-highlight-signature-p)
                           :proportional-fonts
                           nnus-article-proportional-fonts
                           :buttonize-body
                           (nnus-article-state-buttonize-body doc)))))
        (push (plist-get p :text) chunks))))
    (list :chunks chunks
          :xw-anchor xw-anchor
          :xw-fbeg xw-fbeg
          :xw-fend xw-fend)))

(defun nnus-article--html-layout (widget width)
  "Lay out hybrid HTML block WIDGET within WIDTH columns."
  (let* ((doc (nnus-article-doc))
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (w (max 24 (or width 72)))
         (gstyle (nnus-render-effective-glyph-style))
         (graphic-p (display-graphic-p))
         (eff (nnus-article-effective-html-renderer part doc))
         (block-rem (nnus-article-block-remote-images-p doc))
         (meta (plist-get part :html-meta))
         (raw-embed (cdr (assq pid (nnus-article-state-html-embeds doc))))
         (embed (and raw-embed
                     (not (plist-get raw-embed :pending))
                     raw-embed))
         (embed-notice (and embed (plist-get embed :notice)))
         (bar (nnus-article-html-switcher-bar
               (list :active eff
                     :width w
                     :gstyle gstyle
                     :graphic-p graphic-p
                     :webkit-ok (nnus-article-html-webkit-available-p)
                     :shr-ok (nnus-article-html-shr-available-p)
                     :dark-p (nnus-article-html-dark-frame-p)
                     :paper-p (nnus-article-state-html-paper-p doc)
                     :part-id pid)))
         (priv (nnus-article-html-privacy-banner
                meta block-rem w gstyle graphic-p))
         (pfx (nnus-article--html-layout-prefix
               bar priv embed-notice w gstyle graphic-p))
         (body (nnus-article--html-layout-body
                eff part embed embed-notice block-rem w gstyle
                graphic-p doc (plist-get pfx :off))))
    (nnus-article--put-layout-meta
     (cons 'html pid)
     (list :buttons (nreverse (plist-get pfx :buttons))
           :body-off (plist-get pfx :body-off)
           :eff-renderer eff
           :xw-anchor (plist-get body :xw-anchor)
           :xw-fbeg (plist-get body :xw-fbeg)
           :xw-fend (plist-get body :xw-fend)
           :embed embed))
    (apply #'concat
           (nconc (nreverse (plist-get pfx :chunks))
                  (nreverse (plist-get body :chunks))))))

(defun nnus-article--html-attach (widget from to)
  "Attach hybrid HTML WIDGET to FROM..TO, buttons, and `xwidget'."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (doc (nnus-article-doc))
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (meta (nnus-article--get-layout-meta (cons 'html pid)))
         (eff (plist-get meta :eff-renderer))
         (body-off (or (plist-get meta :body-off) 0))
         (xw-anchor (plist-get meta :xw-anchor))
         (xw-fbeg (plist-get meta :xw-fbeg))
         (xw-fend (plist-get meta :xw-fend))
         (embed (plist-get meta :embed)))
    (add-text-properties
     from to
     (list 'nnus-part-id pid 'read-only t 'front-sticky t))
    (dolist (btn (plist-get meta :buttons))
      (let ((p0 (+ from (nth 0 btn)))
            (p1 (+ from (nth 1 btn)))
            (prop (nth 2 btn))
            (val (nth 3 btn)))
        (when (< p0 p1)
          (make-text-button p0 p1
                            :type 'nnus-article-action
                            prop val
                            'nnus-part-id pid))))
    (cond
     ((and (eq eff 'webkit) (integerp xw-anchor) embed)
      (let* ((win (get-buffer-window (current-buffer) t))
             (cw (frame-char-width))
             (w-px (if (window-live-p win)
                       (max 220 (- (window-body-width win t) (* 2 cw)))
                     640))
             (h-px
              (if (window-live-p win)
                  (max 140
                       (floor
                        (* (window-body-height win t)
                           nnus-article-xwidget-max-height-ratio)))
                420))
             (apos (+ from xw-anchor))
             (fb (and (integerp xw-fbeg)
                      (copy-marker (+ from xw-fbeg))))
             (fe (and (integerp xw-fend)
                      (copy-marker (+ from xw-fend)))))
        (nnus-article-html-mount-xwidget
         (current-buffer) apos w-px h-px embed
         (list :part-id pid
               :paper-p (nnus-article-state-html-paper-p doc)
               :footer-beg fb
               :footer-end fe))))
     ((memq eff '(text shr))
      (let ((bfrom (min to (+ from body-off))))
        (when (< bfrom to)
          (nnus-article--buttonize-urls
           bfrom to (nnus-article-state-buttonize-body doc))))))))

(define-widget 'nnus-article-html 'default
  "Top-level block widget for hybrid HTML parts with inline toolbar."
  :textui-layout #'nnus-article--html-layout
  :textui-attach #'nnus-article--html-attach)

(defun nnus-article--mime-button-layout (widget width)
  "Lay out a clickable MIME part button WIDGET within WIDTH columns."
  (let* ((part (widget-get widget :part))
         (res (nnus-article-format-mime-button
               part (max 24 (or width 72))
               (nnus-render-effective-glyph-style)
               (display-graphic-p))))
    (nnus-article--put-layout-meta
     (cons 'mime (plist-get part :id)) res)
    (plist-get res :text)))

(defun nnus-article--mime-button-attach (widget from to)
  "Attach MIME part button WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (part (widget-get widget :part))
         (pid (plist-get part :id))
         (meta (nnus-article--get-layout-meta (cons 'mime pid)))
         (b0 (+ from (or (plist-get meta :btn-start) 0)))
         (b1 (min to (+ from (or (plist-get meta :btn-end)
                                 (max 0 (1- (- to from))))))))
    (add-text-properties from to '(read-only t front-sticky t))
    (when (< b0 b1)
      (add-text-properties
       b0 b1 (list 'nnus-part-id pid 'nnus-mime-part part))
      (make-text-button b0 b1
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

(defun nnus-article--gap-layout (widget _width)
  "Emit a subtle GUI sub-line gap for WIDGET, or empty on TTY."
  (nnus-article-format-pad-line
   (or (widget-get widget :height) 0.22)
   (display-graphic-p)))

(defun nnus-article--gap-attach (widget from to)
  "Attach GUI gap WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (when (< from to)
      (add-text-properties from to '(read-only t front-sticky t)))))

(define-widget 'nnus-article-gap 'default
  "Subtle GUI-only vertical spacing line (zero height on TTY)."
  :textui-layout #'nnus-article--gap-layout
  :textui-attach #'nnus-article--gap-attach)

;;;; Header-line and frame assembly

(defun nnus-article--image-rows (part)
  "Choose TextUI `:image' row height for image PART."
  (let ((h (plist-get part :h)))
    (if (and (integerp h) (> h 0))
        (max 4 (min nnus-article-image-max-rows
                    (ceiling (/ (float h) 16.0))))
      12)))

(defun nnus-article--part-widget
    (part &optional attribution-author next-is-quote)
  "Convert decoded PART plist into a top-level TextUI element.
Optional ATTRIBUTION-AUTHOR and NEXT-IS-QUOTE enrich quote folds and
citation lead-in highlighting."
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
     ((equal kind "html-text")
      (list :type 'nnus-article-html :part part))
     ((or (equal kind "diff")
          (equal kind "code")
          (equal kind "raw"))
      (list :type 'nnus-article-verbatim :part part))
     (t
      (list :type 'nnus-article-prose
            :part part
            :attribution-author attribution-author
            :next-is-quote next-is-quote)))))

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

(defun nnus-article--window-pos-label ()
  "Return concise scroll progress string (`All', `Top', `Bot', or `NN%')."
  (let ((win (get-buffer-window (current-buffer) t)))
    (if (not (window-live-p win))
        "All"
      (let ((top (<= (window-start win) (point-min)))
            (bot (>= (window-end win t) (point-max))))
        (cond
         ((and top bot) "All")
         (top "Top")
         (bot "Bot")
         (t (let* ((tot (max 1 (- (point-max) (point-min))))
                   (pct (min 99 (max 1
                                     (floor (* 100.0
                                               (/ (float (- (window-start win)
                                                            (point-min)))
                                                  (float tot))))))))
              (format "%d%%" pct))))))))

(defun nnus-article--standalone-p ()
  "Return non-nil when `*nnus-article*' has no paired Summary window."
  (let ((sum (nnus-article-summary-buffer)))
    (or (one-window-p t)
        (not (and (buffer-live-p sum)
                  (get-buffer-window sum t))))))

(defun nnus-article--render-header-line ()
  "Return sticky two-zone `header-line-format' string for Article."
  (let* ((doc (nnus-article-doc))
         (headers (nnus-article-state-headers doc))
         (parts (nnus-article-state-parts doc))
         (status (nnus-article-status))
         (aid (nnus-article-current-aid (current-buffer)))
         (sctx (nnus-article-summary-context (nnus-article-summary) aid))
         (html-part (seq-find (lambda (p)
                                (equal (plist-get p :kind) "html-text"))
                              parts))
         (hren (when html-part
                 (nnus-article-effective-html-renderer html-part doc)))
         (att-cnt (cl-count-if
                   (lambda (p)
                     (and (equal (plist-get p :kind) "attachment")
                          (let ((m (or (plist-get p :mime) "")))
                            (not (or (string-prefix-p "audio/" m)
                                     (string-prefix-p "video/" m))))))
                   parts))
         (enc-cnt (cl-count-if
                   (lambda (p)
                     (let ((m (or (plist-get p :mime) "")))
                       (and (equal (plist-get p :kind) "attachment")
                            (or (string-prefix-p "audio/" m)
                                (string-prefix-p "video/" m)))))
                   parts))
         (undown-p (seq-some (lambda (p)
                               (eq (plist-get p :undownloaded) t))
                             parts))
         (susp-p (and nnus-article-suspicious-header-check
                      (not (null (nnus-article-format-suspicious-headers
                                  headers)))))
         (spec
          (nnus-article-format-header-line-spec
           (list :raw-p (nnus-article-state-raw-mode doc)
                 :html-source-p
                 (eq (plist-get (nnus-article-state-wash doc)
                                :html_source)
                     t)
                 :headers-mode (nnus-article-state-headers-mode doc)
                 :loading-p (and (stringp status)
                                 (string-match-p "Fetching\\|Loading"
                                                 status))
                 :subject (nnus-article--header-lookup headers "subject")
                 :aid aid
                 :suspicious-p susp-p
                 :offline-p (not nnus-plugged)
                 :wash (nnus-article-state-wash doc)
                 :server-kind (plist-get sctx :server-kind)
                 :html-renderer hren
                 :charset (nnus-article-state-charset doc)
                 :prefer (nnus-article-state-prefer doc)
                 :att-count att-cnt
                 :enc-count enc-cnt
                 :undownloaded-p undown-p
                 :group-name (plist-get sctx :group-name)
                 :unread (plist-get sctx :unread)
                 :standalone-p (nnus-article--standalone-p)
                 :date-epoch (nnus-article-state-date-epoch doc)
                 :pos-label (nnus-article--window-pos-label)
                 :gstyle (nnus-render-effective-glyph-style)))))
    (nnus-render-header-line-zones spec (window-body-width))))

(defun nnus-article--sync-header-line ()
  "Sync buffer-local `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-article--render-header-line)))))

(defun nnus-article--extract-trailing-author (part)
  "Return citation author from the last non-empty line of text PART."
  (when (and part (equal (plist-get part :kind) "text"))
    (let* ((txt (or (plist-get part :text) ""))
           (lines (nreverse (split-string txt "\n")))
           (last-ln (seq-find (lambda (s)
                                (not (string-empty-p (string-trim s))))
                              lines)))
      (and last-ln (nnus-article-format-extract-author last-ln)))))

(defun nnus-article--inlined-part-widget (part inlined)
  "Build a top-level widget for INLINED text/diff payload of PART."
  (let* ((pid (plist-get part :id))
         (notice-p (plist-get inlined :notice-p))
         (imime (or (plist-get inlined :mime)
                    (plist-get part :mime)
                    "text/plain"))
         (ikind (cond
                 (notice-p "notice")
                 ((member imime '("text/x-diff" "text/x-patch")) "diff")
                 (t "text"))))
    (nnus-article--part-widget
     (list :id pid
           :kind ikind
           :mime imime
           :bytes (or (plist-get inlined :bytes) 0)
           :text (or (plist-get inlined :text) "")))))

(defun nnus-article--render-banners (doc headers parts graphic-p)
  "Build reversed list of notice and attachment widgets below HEADERS.
Inspects DOC, PARTS, and GRAPHIC-P."
  (let ((items nil))
    (when (and nnus-article-suspicious-header-check headers)
      (when-let* ((warns (nnus-article-format-suspicious-headers
                          headers)))
        (when graphic-p
          (push (list :type 'nnus-article-gap :height 0.18) items))
        (push (list :type 'nnus-article-banner
                    :kind 'warning
                    :text (concat "Header warning: "
                                  (mapconcat #'identity warns "; ")))
              items)))
    (let ((revs (nnus-article-state-revisions doc)))
      (when (and (integerp revs) (> revs 1))
        (when graphic-p
          (push (list :type 'nnus-article-gap :height 0.18) items))
        (push (list :type 'nnus-article-banner
                    :kind 'info
                    :text (format "Feed entry updated (%d stored revisions)"
                                  revs))
              items)))
    (when (nnus-article-state-header-attachments doc)
      (let ((atts (seq-filter
                   (lambda (p)
                     (let ((k (plist-get p :kind)))
                       (or (equal k "attachment")
                           (and (nnus-article-state-show-images doc)
                                (equal k "image")))))
                   parts)))
        (when atts
          (when graphic-p
            (push (list :type 'nnus-article-gap :height 0.18) items))
          (push (list :type 'nnus-article-header-attachments
                      :attachments atts)
                items))))
    items))

(defun nnus-article--render-parts (doc parts)
  "Build reversed list of TextUI body block widgets for DOC and PARTS."
  (let* ((vis-parts
          (seq-remove
           (lambda (p)
             (and (not (nnus-article-state-show-images doc))
                  (equal (plist-get p :kind) "image")))
           parts))
         (vec (vconcat vis-parts))
         (n (length vec))
         (no-blank (eq (plist-get (nnus-article-state-wash doc)
                                  :all_blank_lines)
                       t))
         (items nil))
    (dotimes (i n)
      (let* ((part (aref vec i))
             (prev (and (> i 0) (aref vec (1- i))))
             (next (and (< (1+ i) n) (aref vec (1+ i))))
             (next-is-quote (and next
                                 (equal (plist-get next :kind) "quote")))
             (attrib-author (and (equal (plist-get part :kind) "quote")
                                 (nnus-article--extract-trailing-author
                                  prev)))
             (pid (plist-get part :id))
             (kind (plist-get part :kind))
             (inlined (cdr (assq pid
                                 (nnus-article-state-inlined-parts doc))))
             (is-att (or (equal kind "attachment")
                         (and (equal kind "image")
                              (not (and (stringp (plist-get part :file))
                                        (file-readable-p
                                         (plist-get part :file))))))))
        (when (> i 0)
          (let* ((txt (plist-get part :text))
                 (starts-blank
                  (and (not (plist-get part :collapsed))
                       (stringp txt)
                       (string-prefix-p "\n" txt))))
            (unless (or no-blank starts-blank)
              (push (list :type 'nnus-article-sep) items))))
        (when (and (nnus-article-state-mime-buttons-all doc)
                   (not is-att))
          (push (list :type 'nnus-article-mime-button :part part) items))
        (if (and inlined (not is-att))
            (push (nnus-article--inlined-part-widget part inlined) items)
          (push (nnus-article--part-widget
                 part attrib-author next-is-quote)
                items)
          (when (and inlined is-att)
            (push (nnus-article--inlined-part-widget part inlined)
                  items)))))
    items))

(defun nnus-article-render (_state)
  "Render `*nnus-article*' as a flat top-level sequence of blocks."
  (nnus-article--sync-header-line)
  (let* ((doc (nnus-article-doc))
         (headers (nnus-article-state-headers doc))
         (parts (nnus-article-state-parts doc))
         (status (nnus-article-status))
         (graphic-p (display-graphic-p))
         (items nil))
    (setf (nnus-article-state-urls doc) nil
          (nnus-article-state-layout-meta doc)
          (make-hash-table :test 'equal))
    (when headers
      (push (list :type 'nnus-article-headers :headers headers) items))
    (when (and (stringp status) (not (string-empty-p status)))
      (let ((bkind (if (string-match-p "unavailable\\|error\\|offline"
                                       status)
                       'error
                     'info)))
        (push (list :type 'nnus-article-banner
                    :kind bkind
                    :text status)
              items)))
    (unless status
      (setq items
            (nconc (nnus-article--render-parts doc parts)
                   (nnus-article--render-banners
                    doc headers parts graphic-p)
                   items)))
    (or (nreverse items)
        (list (list :type 'nnus-article-banner
                    :kind 'info
                    :text "(no article selected)")))))

(setq nnus-article-render-handler #'nnus-article-render
      nnus-article-sync-header-line-handler
      #'nnus-article--sync-header-line)

(provide 'nnus-article-widgets)
;;; nnus-article-widgets.el ends here
