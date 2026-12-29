;;; check-doc-sync.el --- Verify Elisp frontend docs against code -*- lexical-binding: t; -*-

;; Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

;; nnus is free software: you can redistribute it and/or modify it
;; under the terms of the GNU General Public License as published by
;; the Free Software Foundation, either version 3 of the License, or
;; (at your option) any later version.

;; nnus is distributed in the hope that it will be useful, but
;; WITHOUT ANY WARRANTY; without even the implied warranty of
;; MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
;; General Public License for more details.

;; You should have received a copy of the GNU General Public License
;; along with nnus.  If not, see <https://www.gnu.org/licenses/>.

;;; Commentary:

;; Batch helper invoked by `build-aux/check-doc-sync.sh' to verify
;; zero drift between the live Emacs Lisp frontend (`lisp/*.el') and
;; the split Texinfo frontend reference manuals (`doc/keymaps-ref.texi',
;; `doc/commands-ref.texi', and `doc/options-faces-ref.texi').  Checks
;; modules, modes, keymaps, all 8 runtime keymap bindings (`@item' and
;; `@itemx'), semantic `@deffn Command' definitions, single-authoritative
;; `@defopt' definitions, `@defvr Face' entries, and `@defvar' hooks.

;;; Code:

(require 'cl-lib)

(defconst nnus-doc-sync--runtime-maps
  '(nnus-group-mode-map
    nnus-topic-mode-map
    nnus-server-mode-map
    nnus-browse-mode-map
    nnus-category-mode-map
    nnus-summary-mode-map
    nnus-article-mode-map
    nnus-article-mime-button-map)
  "Runtime keymaps whose full leaf bindings must be documented.")

(defun nnus-doc-sync--texi-key (str)
  "Format key description STR to match Texinfo `@kbd' entries."
  (let ((case-fold-search nil)
        (s (replace-regexp-in-string "@" "@@" str t t)))
    (setq s (replace-regexp-in-string "{" "@{" s t t))
    (setq s (replace-regexp-in-string "}" "@}" s t t))
    (replace-regexp-in-string
     "\\<\\(SPC\\|RET\\|DEL\\|TAB\\)\\>" "@key{\\1}" s t)))

(defun nnus-doc-sync--own-keymap (km)
  "Return a copy of KM stripped of its inherited parent keymap."
  (let ((copy (copy-keymap km)))
    (set-keymap-parent copy nil)
    copy))

(defun nnus-doc-sync--collect-keymap (km prefix)
  "Return leaf key descriptions in KM prefixed by vector PREFIX."
  (let (out)
    (map-keymap
     (lambda (ev def)
       (when (and def (not (eq def 'undefined)))
         (let ((vec (vconcat prefix (vector ev))))
           (cond
            ((keymapp def)
             (setq out (nconc out
                              (nnus-doc-sync--collect-keymap
                               def vec))))
            ((and (symbolp def) (boundp def)
                  (keymapp (symbol-value def)))
             (setq out (nconc out
                              (nnus-doc-sync--collect-keymap
                               (symbol-value def) vec))))
            (t
             (push (key-description vec) out))))))
     km)
    out))

(defun nnus-doc-sync--public-p (name)
  "Return non-nil when symbol NAME is a public `nnus' identifier."
  (and (or (string= name "nnus")
           (string-prefix-p "nnus-" name))
       (not (string-match-p "--" name))
       (not (string-prefix-p "nnus-doc-sync-" name))))

(defun nnus-doc-sync--section-text (full map-sym)
  "Extract the keymap subsection for MAP-SYM from FULL text."
  (let* ((hdr (format "(@code{%s})" (symbol-name map-sym)))
         (start (string-search hdr full)))
    (when start
      (let ((end (or (string-search "\n@subheading " full (+ start 1))
                     (string-search "\n@node " full (+ start 1))
                     (length full))))
        (substring full start end)))))

(defun nnus-doc-sync--count-occurrences (needle haystack)
  "Count non-overlapping occurrences of NEEDLE in HAYSTACK."
  (let ((count 0)
        (pos 0))
    (while (setq pos (string-search needle haystack pos))
      (setq count (1+ count)
            pos (+ pos (length needle))))
    count))

(defun nnus-doc-sync--check-items
    (errors label items text prefix &optional exact-once)
  "Check ITEMS of kind LABEL against TEXT using Texinfo PREFIX.
When EXACT-ONCE is non-nil, require exactly one definition across TEXT.
Appends formatted diagnostics onto ERRORS and returns ERRORS."
  (dolist (item items)
    (let* ((needle (concat "\n" prefix " " item "\n"))
           (n (nnus-doc-sync--count-occurrences needle text)))
      (cond
       ((= n 0)
        (push (format "missing %s (%s): %s" label prefix item) errors))
       ((and exact-once (> n 1))
        (push (format "duplicate %s (%s, %dx): %s" label prefix n item)
              errors)))))
  errors)

(defun nnus-doc-sync--read-file (path)
  "Read UTF-8 file PATH into a string with leading newline."
  (with-temp-buffer
    (insert "\n")
    (insert-file-contents path)
    (buffer-string)))

(defun nnus-doc-sync--read-all-texi (doc-dir)
  "Read and concatenate all non-FDL `.texi' files in DOC-DIR."
  (let ((files (sort (directory-files doc-dir t "\\.texi\\'")
                     #'string<)))
    (with-temp-buffer
      (dolist (f files)
        (unless (string= (file-name-nondirectory f) "fdl.texi")
          (insert "\n")
          (insert-file-contents f)
          (goto-char (point-max))))
      (buffer-string))))

(defun nnus-doc-sync--run (lisp-dir doc-dir)
  "Verify LISP-DIR symbols and keymaps against DOC-DIR manuals."
  (let* ((el-files (sort (directory-files lisp-dir nil "\\`[^.].*\\.el\\'")
                         #'string<))
         (km-text (nnus-doc-sync--read-file
                   (expand-file-name "keymaps-ref.texi" doc-dir)))
         (cmd-text (nnus-doc-sync--read-file
                    (expand-file-name "commands-ref.texi" doc-dir)))
         (opt-text (nnus-doc-sync--read-file
                    (expand-file-name "options-faces-ref.texi" doc-dir)))
         (all-texi (nnus-doc-sync--read-all-texi doc-dir))
         (errors nil)
         (modes nil)
         (keymaps nil)
         (customs nil)
         (faces nil)
         (hooks nil)
         (commands nil))
    (dolist (f el-files)
      (require (intern (file-name-sans-extension f))))
    (mapatoms
     (lambda (sym)
       (let ((name (symbol-name sym)))
         (when (nnus-doc-sync--public-p name)
           (when (and (fboundp sym) (commandp sym))
             (push name commands)
             (when (and (string-suffix-p "-mode" name)
                        (or (get sym 'derived-mode-parent)
                            (eq sym 'nnus-topic-mode)))
               (push name modes)))
           (when (and (boundp sym) (keymapp (symbol-value sym))
                      (string-suffix-p "-map" name))
             (push name keymaps))
           (when (and (custom-variable-p sym)
                      (not (string-suffix-p "-mode-hook" name)))
             (push name customs))
           (when (facep sym)
             (push name faces))
           (when (and (boundp sym)
                      (or (string-suffix-p "-hook" name)
                          (string-suffix-p "-functions" name)
                          (string-suffix-p "-function" name)))
             (push name hooks))))))
    (setq modes (sort (delete-dups modes) #'string<)
          keymaps (sort (delete-dups keymaps) #'string<)
          customs (sort (delete-dups customs) #'string<)
          faces (sort (delete-dups faces) #'string<)
          hooks (sort (delete-dups hooks) #'string<)
          commands (sort (delete-dups commands) #'string<))
    (setq errors (nnus-doc-sync--check-items
                  errors "module" el-files km-text "@item"))
    (setq errors (nnus-doc-sync--check-items
                  errors "mode" modes km-text "@item"))
    (setq errors (nnus-doc-sync--check-items
                  errors "keymap" keymaps km-text "@item"))
    (setq errors (nnus-doc-sync--check-items
                  errors "defcustom" customs opt-text "@defopt" t))
    (setq errors (nnus-doc-sync--check-items
                  errors "defcustom (manual-wide)" customs all-texi
                  "@defopt" t))
    (setq errors (nnus-doc-sync--check-items
                  errors "defface" faces opt-text "@defvr Face" t))
    (setq errors (nnus-doc-sync--check-items
                  errors "hook" hooks opt-text "@defvar" t))
    (setq errors (nnus-doc-sync--check-items
                  errors "command" commands cmd-text "@deffn Command" t))
    (dolist (msym nnus-doc-sync--runtime-maps)
      (let ((sec (nnus-doc-sync--section-text km-text msym)))
        (if (not sec)
            (push (format "missing keymap section: %s" msym) errors)
          (dolist (k (delete-dups
                      (nnus-doc-sync--collect-keymap
                       (nnus-doc-sync--own-keymap
                        (symbol-value msym))
                       [])))
            (let* ((ek (nnus-doc-sync--texi-key k))
                   (n1 (concat "\n@item " ek "\n"))
                   (n2 (concat "\n@itemx " ek "\n")))
              (unless (or (string-search n1 sec)
                          (string-search n2 sec))
                (push (format "missing binding in %s: %s" msym k)
                      errors)))))))
    (if errors
        (progn
          (dolist (err (nreverse errors))
            (princ (format "check-doc-sync.el: %s\n" err)
                   #'external-debugging-output))
          (kill-emacs 1))
      (princ
       (format
        "check-doc-sync.el: OK (%d mods %d maps %d cmds %d opts %d faces %d hooks)\n"
        (length el-files) (length keymaps) (length commands)
        (length customs) (length faces) (length hooks))))))

(let ((args command-line-args-left))
  (setq command-line-args-left nil)
  (unless (= (length args) 2)
    (princ "Usage: check-doc-sync.el LISP-DIR DOC-DIR\n"
           #'external-debugging-output)
    (kill-emacs 2))
  (nnus-doc-sync--run (nth 0 args) (nth 1 args)))

(provide 'check-doc-sync)
;;; check-doc-sync.el ends here
