;;; nnus-article-wash.el --- Article washing and display toggles for nnus -*- lexical-binding: t; -*-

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

;; Declarative daemon-side and zero-RPC client-side article washing
;; commands (`W *', `W E *', `W T *', `W M *', `W D *', `W G *',
;; `W H *', `W W *', `W Y *') and inline HTML toolbar action dispatch
;; for `*nnus-article*'.
;;
;; Depends one-way on `nnus-article-view', `nnus-article-html', and
;; `nnus-mime'.

;;; Code:

(require 'button)
(require 'cl-lib)
(require 'nnus-article-html)
(require 'nnus-article-view)
(require 'nnus-mime)
(require 'seq)
(require 'subr-x)

;;;; Washing context and core toggle helpers

(defun nnus-article-wash-context ()
  "Return `(SUM ART-BUF AID SAME-P FETCHED-P VIEW GID)' for washing.
Signals `user-error' if no article is selected or under Summary point."
  (let* ((in-art (derived-mode-p 'nnus-article-mode))
         (existing (get-buffer nnus-article-buffer-name))
         (aid-hint (cond
                    (in-art (nnus-article-current-aid (current-buffer)))
                    ((and (not (derived-mode-p 'nnus-summary-mode))
                          (buffer-live-p existing))
                     (nnus-article-current-aid existing))
                    (t nil)))
         (sum-hint (and in-art (nnus-article-summary)))
         (sctx (nnus-article-summary-context sum-hint aid-hint))
         (sum (or sum-hint (plist-get sctx :summary)))
         (aid (or aid-hint (plist-get sctx :aid)))
         (view (plist-get sctx :view))
         (gid (plist-get sctx :group)))
    (unless aid
      (user-error "No article selected"))
    (let* ((abuf (nnus-article-ensure-buffer sum))
           (same-p (and (eql aid (nnus-article-current-aid abuf))
                        (nnus-article-ready-p abuf)))
           (fetched-p
            (or (and same-p
                     (>= (nnus-article-state-residency
                          (nnus-article-doc abuf))
                         2))
                (plist-get sctx :fetched-p))))
      (unless same-p
        (with-current-buffer abuf
          (nnus-article-reset-transient-state)))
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
         (doc (nnus-article-doc abuf)))
    (nnus-article-display
     sum aid
     :select (not same-p)
     :view view
     :group gid
     :headers (nnus-article-state-headers-mode doc)
     :raw nil
     :charset (nnus-article-state-charset doc)
     :wash (nnus-article-state-wash doc)
     :prefer (nnus-article-state-prefer doc)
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
      (let* ((doc (nnus-article-doc))
             (cur (eq (plist-get (nnus-article-state-wash doc) key) t)))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setf (nnus-article-state-wash doc)
              (if next
                  (plist-put (copy-sequence (nnus-article-state-wash doc))
                             key t)
                (nnus-article-plist-delete
                 (nnus-article-state-wash doc) key)))))
    (nnus-article-redisplay-washed ctx t)
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article--set-wash-date (mode label)
  "Set daemon wash date format to MODE and report LABEL."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf (nnus-article-state-date-user-p doc) nil
              (nnus-article-state-wash doc)
              (plist-put (copy-sequence (nnus-article-state-wash doc))
                         :date mode))))
    (nnus-article-redisplay-washed ctx t)
    (message "Article date format: %s" label)))

(defun nnus-article--set-header-fold (mode label)
  "Set daemon wash header folding mode to MODE and report LABEL."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf (nnus-article-state-wash doc)
              (plist-put (copy-sequence (nnus-article-state-wash doc))
                         :header_fold mode))))
    (nnus-article-redisplay-washed ctx t)
    (message "Article headers: %s" label)))

(defun nnus-article--toggle-hide-citation (mode label &optional arg)
  "Toggle citation hiding MODE (`all', `maybe', `followups') with ARG.
LABEL describes the active hiding scope."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let* ((doc (nnus-article-doc))
             (cur (plist-get (nnus-article-state-wash doc)
                             :hide_citation)))
        (setq next
              (cond
               ((and (integerp arg) (< arg 0)) "show")
               ((eq arg '-) "show")
               ((and arg (not (equal arg 0))) mode)
               ((equal cur mode) "show")
               (t mode)))
        (setf (nnus-article-state-wash doc)
              (plist-put (copy-sequence (nnus-article-state-wash doc))
                         :hide_citation next))))
    (nnus-article-redisplay-washed ctx t)
    (message "%s: %s" label (if (equal next "show") "shown" "hidden"))
    next))

(defun nnus-article--toggle-highlight (which label &optional arg)
  "Toggle pure-display highlight WHICH in `*nnus-article*'.
Reports LABEL and honors numeric prefix ARG without issuing an RPC
when the current article is already rendered."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((cur (pcase which
                   ('headers (nnus-article-highlight-headers-p))
                   ('citation (nnus-article-highlight-citation-p))
                   ('signature (nnus-article-highlight-signature-p))
                   ('all (and (nnus-article-highlight-headers-p)
                              (nnus-article-highlight-citation-p)
                              (nnus-article-highlight-signature-p))))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (nnus-article-set-highlight which next)))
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
      (let* ((st (nnus-article-doc))
             (cur (pcase slot
                    (:emphasis-p (nnus-article-state-emphasis-p st))
                    (:buttonize-body
                     (nnus-article-state-buttonize-body st))
                    (:buttonize-headers
                     (nnus-article-state-buttonize-headers st))
                    (:header-attachments
                     (nnus-article-state-header-attachments st)))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (pcase slot
          (:emphasis-p (setf (nnus-article-state-emphasis-p st) next))
          (:buttonize-body
           (setf (nnus-article-state-buttonize-body st) next))
          (:buttonize-headers
           (setf (nnus-article-state-buttonize-headers st) next))
          (:header-attachments
           (setf (nnus-article-state-header-attachments st) next)))))
    (if same-p
        (nnus-article-refresh abuf t)
      (nnus-article-redisplay-washed ctx nil))
    (message "%s: %s" label (if next "on" "off"))
    next))

(defun nnus-article-enable-mime-buttons (&optional show-all-parts)
  "Enable clickable MIME buttons on all parts of the active article.
When SHOW-ALL-PARTS is non-nil, also expand all alternatives."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (need-rpc (or (not same-p) (and show-all-parts t))))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf (nnus-article-state-mime-buttons-all doc) t)
        (when show-all-parts
          (setf (nnus-article-state-wash doc)
                (plist-put (copy-sequence (nnus-article-state-wash doc))
                           :view_all_parts t)))))
    (if need-rpc
        (nnus-article-redisplay-washed ctx t)
      (nnus-article-refresh abuf t))))

(defun nnus-article-repair-multipart ()
  "Request broken-multipart repair for the active article and redisplay."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx)))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf (nnus-article-state-wash doc)
              (plist-put (copy-sequence (nnus-article-state-wash doc))
                         :repair_multipart t))))
    (nnus-article-redisplay-washed ctx t)))

(defun nnus-article-apply-caesar (&optional arg)
  "Apply or toggle Caesar cipher rotation by ARG (default 13)."
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (shift (if arg
                    (mod (prefix-numeric-value arg) 26)
                  13))
         (active nil))
    (with-current-buffer abuf
      (let* ((doc (nnus-article-doc))
             (cur (plist-get (nnus-article-state-wash doc) :caesar)))
        (cond
         ((or (= shift 0) (and (null arg) (eql cur 13)))
          (setf (nnus-article-state-wash doc)
                (nnus-article-plist-delete
                 (nnus-article-state-wash doc) :caesar)
                active nil))
         (t
          (setf (nnus-article-state-wash doc)
                (plist-put (copy-sequence (nnus-article-state-wash doc))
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
      (setf (nnus-article-state-headers-mode (nnus-article-doc)) mode))
    (nnus-article-redisplay-washed ctx t)))

;;;; Whitespace and empty-line washing (`W E *')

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

;;;; Date formatting washing (`W T *')

;;;###autoload
(defun nnus-article-date-user ()
  "Format the Date header using `nnus-article-date-user-format'."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx)))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf (nnus-article-state-date-user-p doc) t
              (nnus-article-state-wash doc)
              (nnus-article-plist-delete
               (nnus-article-state-wash doc) :date))))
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

;;;; MIME washing (`W M *')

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
      (setf (nnus-article-state-charset (nnus-article-doc))
            (if (and val (not (string-empty-p val))) val nil)))
    (nnus-article-redisplay-washed ctx t)
    (message "Article charset: %s"
             (or (nnus-article-state-charset (nnus-article-doc abuf))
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
      (let* ((doc (nnus-article-doc))
             (cur (not (eq (plist-get (nnus-article-state-wash doc)
                                      :decode_mime_words)
                           :false))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setf (nnus-article-state-wash doc)
              (if next
                  (nnus-article-plist-delete
                   (nnus-article-state-wash doc) :decode_mime_words)
                (plist-put (copy-sequence (nnus-article-state-wash doc))
                           :decode_mime_words :false)))))
    (nnus-article-redisplay-washed ctx t)
    (message "MIME word decoding: %s" (if next "on" "off"))
    next))

;;;; Display, HTML, and image washing (`W D *')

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
  "Show inline and remote HTML images for the current article (`W D W').
Overrides `nnus-article-block-remote-images' for this article only;
switching to another article automatically restores the default
privacy policy."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx))
         (need-fetch nil))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf need-fetch
              (and (eq (plist-get (nnus-article-state-wash doc)
                                  :remove_images)
                       t)
                   (not (seq-some
                         (lambda (p)
                           (equal (plist-get p :kind) "image"))
                         (nnus-article-state-parts doc))))
              (nnus-article-state-show-images doc) t
              (nnus-article-state-remote-images-override doc) 'allow
              (nnus-article-state-html-embeds doc) nil
              (nnus-article-state-wash doc)
              (nnus-article-plist-delete
               (nnus-article-state-wash doc) :remove_images))))
    (if (and same-p (not need-fetch))
        (progn
          (nnus-article-refresh abuf t)
          (nnus-article-maybe-fetch-embed-html abuf))
      (nnus-article-redisplay-washed ctx t))
    (message "Article images: shown (current article)")))

;;;###autoload
(defun nnus-article-remove-images ()
  "Hide inline and remote HTML images in `*nnus-article*' (`W D D')."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (same-p (nth 3 ctx)))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setf (nnus-article-state-show-images doc) nil
              (nnus-article-state-remote-images-override doc) 'block
              (nnus-article-state-html-embeds doc) nil
              (nnus-article-state-wash doc)
              (plist-put (copy-sequence (nnus-article-state-wash doc))
                         :remove_images t))))
    (if same-p
        (progn
          (nnus-article-refresh abuf t)
          (nnus-article-maybe-fetch-embed-html abuf))
      (nnus-article-redisplay-washed ctx nil))
    (message "Article images: hidden")))

;;;###autoload
(defun nnus-article-cycle-html-renderer ()
  "Cycle the HTML renderer for the current article (`webkit'|`shr'|`text').
Only offers renderers available in the active frame environment;
on text terminals, toggles between rendered text and HTML source."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let* ((doc (nnus-article-doc))
             (part (seq-find (lambda (p)
                               (equal (plist-get p :kind) "html-text"))
                             (nnus-article-state-parts doc)))
             (cur (if part
                      (nnus-article-effective-html-renderer part doc)
                    (or (nnus-article-state-html-renderer doc) 'text)))
             (ring (delq nil
                         (list (when (nnus-article-html-webkit-available-p)
                                 'webkit)
                               (when (and (display-graphic-p)
                                          (nnus-article-html-shr-available-p))
                                 'shr)
                               'text
                               'source)))
             (tail (cdr (memq cur ring))))
        (setq next (or (car tail) (car ring)))
        (setf (nnus-article-state-html-renderer doc) next)))
    (if (eq next 'source)
        (nnus-article-wash-html 1)
      (let ((was-src nil))
        (with-current-buffer abuf
          (setq was-src
                (eq (plist-get (nnus-article-state-wash (nnus-article-doc))
                               :html_source)
                    t)))
        (if was-src
            (nnus-article-wash-html -1)
          (nnus-article-refresh abuf t)
          (when (memq next '(webkit shr))
            (nnus-article-maybe-fetch-embed-html abuf)))))
    (message "HTML renderer: %s" next)
    next))

;;;###autoload
(defun nnus-article-toggle-html-paper ()
  "Toggle light-paper styling for embedded HTML in the current article.
Applies to the current article only and restores the configured
`nnus-article-html-dark-mode' default on the next article."
  (interactive)
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let ((doc (nnus-article-doc)))
        (setq next (not (nnus-article-state-html-paper-p doc)))
        (setf (nnus-article-state-html-paper-p doc) next)
        (nnus-article-html-restyle-buffer abuf next)))
    (nnus-article-refresh abuf t)
    (message "HTML paper background: %s" (if next "light paper" "theme"))
    next))

;;;###autoload
(defun nnus-article-emojize-symbols (&optional arg)
  "Toggle emoji presentation on supported Unicode symbols (`W D e').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :emojize "Emoji presentation" arg))

;;;; Header folding (`W G *') and highlighting (`W H *')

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

;;;###autoload
(defun nnus-article-highlight-signature (&optional arg)
  "Toggle signature block highlighting (`W H s').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-highlight 'signature "Signature highlight" arg))

;;;###autoload
(defun nnus-article-highlight-citation (&optional arg)
  "Toggle cited passage highlighting (`W H c').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-highlight 'citation "Citation highlight" arg))

;;;###autoload
(defun nnus-article-highlight-headers (&optional arg)
  "Toggle RFC 5322 header highlighting (`W H h').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article--toggle-highlight 'headers "Header highlight" arg))

;;;###autoload
(defun nnus-article-highlight (&optional arg)
  "Toggle header, citation, and signature highlighting (`W H a').
With prefix ARG, positive enables all and non-positive disables all."
  (interactive "P")
  (nnus-article--toggle-highlight 'all "Article highlighting" arg))

;;;; Hiding washes (`W W *')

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
      (setf (nnus-article-state-headers-mode (nnus-article-doc)) next))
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
      (let* ((doc (nnus-article-doc))
             (cur (nnus-article-state-headers-mode doc)))
        (setf next
              (cond
               ((or (eq arg '-) (and (integerp arg) (< arg 0)))
                (if nnus-article-verbose-headers 'all 'standard))
               ((and (consp arg) (>= (car arg) 16)) 'none)
               ((eq cur 'all) 'standard)
               ((eq cur 'none)
                (if nnus-article-verbose-headers 'all 'standard))
               (t 'none))
              (nnus-article-state-headers-mode doc) next)))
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
      (let* ((doc (nnus-article-doc))
             (wash (nnus-article-state-wash doc))
             (active
              (and (eq (plist-get wash :signature_hide) t)
                   (eq (plist-get wash :hide_pem) t)
                   (eq (plist-get wash :strip_banner) t))))
        (setq hide-p (nnus-article--wash-bool-target active arg))
        (if hide-p
            (let ((w (copy-sequence wash)))
              (setf w (plist-put w :hide_citation "all")
                    w (plist-put w :signature_hide t)
                    w (plist-put w :hide_pem t)
                    w (plist-put w :strip_banner t)
                    w (plist-put w :hide_list_identifiers t)
                    (nnus-article-state-wash doc) w
                    (nnus-article-state-headers-mode doc) 'standard))
          (let ((w wash))
            (dolist (k '(:signature_hide :hide_pem :strip_banner
                                         :hide_list_identifiers))
              (setq w (nnus-article-plist-delete w k)))
            (setf w (plist-put (copy-sequence w)
                               :hide_citation "show")
                  (nnus-article-state-wash doc) w
                  (nnus-article-state-headers-mode doc)
                  (if nnus-article-verbose-headers 'all 'standard))))))
    (nnus-article-redisplay-washed ctx t)
    (message "Hide article gruft: %s" (if hide-p "on" "off"))
    hide-p))

;;;; Outlook deuglification (`W Y *') and single-key washes (`W <x>')

;;;###autoload
(defun nnus-article-outlook-deuglify (&optional arg)
  "Toggle full Outlook deuglification (unwrap, attrib, cite) (`W Y f').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let* ((ctx (nnus-article-wash-context))
         (abuf (nth 1 ctx))
         (next nil))
    (with-current-buffer abuf
      (let* ((doc (nnus-article-doc))
             (wash (nnus-article-state-wash doc))
             (cur (and (eq (plist-get wash :outlook_unwrap) t)
                       (eq (plist-get wash :outlook_attribution) t)
                       (eq (plist-get wash :outlook_citation) t))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (if next
            (let ((w (copy-sequence wash)))
              (setf w (plist-put w :outlook_unwrap t)
                    w (plist-put w :outlook_attribution t)
                    w (plist-put w :outlook_citation t)
                    (nnus-article-state-wash doc) w))
          (let ((w wash))
            (dolist (k '(:outlook_unwrap :outlook_attribution
                                         :outlook_citation))
              (setq w (nnus-article-plist-delete w k)))
            (setf (nnus-article-state-wash doc) w)))))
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
      (let* ((doc (nnus-article-doc))
             (wash (nnus-article-state-wash doc))
             (cur (eq (plist-get wash :html_source) t))
             (has-html-part
              (seq-some (lambda (p)
                          (equal (plist-get p :mime) "text/html"))
                        (nnus-article-state-parts doc))))
        (setq next (nnus-article--wash-bool-target cur arg))
        (setf (nnus-article-state-wash doc)
              (if next
                  (plist-put (copy-sequence wash) :html_source t)
                (nnus-article-plist-delete wash :html_source)))
        (cond
         ((and next (not has-html-part))
          (setf (nnus-article-state-prefer doc)
                ["text/html" "text/plain"]))
         ((not next)
          (setf (nnus-article-state-prefer doc) nil)))))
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

;;;; Inline toolbar and banner action dispatch

(defun nnus-article-wash--dispatch-action (button)
  "Dispatch inline toolbar or banner action stored on BUTTON."
  (let ((act (or (button-get button 'nnus-html-action)
                 (button-get button 'nnus-banner-action)))
        (doc (nnus-article-doc)))
    (pcase act
      ((or 'webkit 'shr 'text)
       (setf (nnus-article-state-html-renderer doc) act)
       (if (eq (plist-get (nnus-article-state-wash doc) :html_source) t)
           (nnus-article-wash-html -1)
         (nnus-article-refresh (current-buffer) t)
         (when (memq act '(webkit shr))
           (nnus-article-maybe-fetch-embed-html (current-buffer)))))
      ('source
       (setf (nnus-article-state-html-renderer doc) 'source)
       (unless (eq (plist-get (nnus-article-state-wash doc) :html_source)
                   t)
         (nnus-article-wash-html 1)))
      ('ext (nnus-article-browse-html-article))
      ('paper (nnus-article-toggle-html-paper))
      ('load-images (nnus-article-show-images))
      ('repair-multipart (nnus-article-repair-multipart))
      ('decode-charset (call-interactively #'nnus-article-decode-charset))
      ('expand-xwidget
       (nnus-article-html-toggle-expand
        (current-buffer) (button-get button 'nnus-part-id))))))

(setq nnus-article-action-handler #'nnus-article-wash--dispatch-action)

(provide 'nnus-article-wash)
;;; nnus-article-wash.el ends here
