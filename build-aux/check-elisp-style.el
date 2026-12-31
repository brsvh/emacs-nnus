;;; check-elisp-style.el --- AST Elisp style and hygiene gate -*- lexical-binding: t; -*-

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

;; Inspect Emacs Lisp runtime modules under `lisp/' using the native
;; Lisp reader (strictly skipping comments and docstrings) to verify:
;;
;; 1. Modern Emacs 29+ `keymap.el' APIs only (forbidding `define-key',
;;    `lookup-key', `global-set-key', `local-set-key',
;;    `substitute-key-definition', and `kbd').
;; 2. GNU Appendix D naming (no `-face' suffix on `defface', no
;;    `-dir', `-fn', or `-hooks' suffixes on `nnus-*' definitions).
;; 3. Zero `#RRGGBB' / `#RGB' hex color literals in `lisp/'.
;; 4. Cross-view face prefix isolation (shared faces live under
;;    `nnus-ui-*' / `nnus-faces.el').
;; 5. Zero pre-1.0 obsolete alias forms.
;; 6. AST-level zero legacy Gnus calls, variable references, and face
;;    `:inherit' targets without docstring false positives.
;; 7. Hidden internal buffers call `buffer-disable-undo'.

;;; Code:

(require 'cl-lib)
(require 'subr-x)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(defconst nnus-style--legacy-keymap-fns
  '(define-key
    lookup-key
    global-set-key
    local-set-key
    substitute-key-definition
    kbd)
  "Legacy keymap functions forbidden in `lisp/'.")

(defconst nnus-style--obsolete-forms
  '(define-obsolete-function-alias
     define-obsolete-variable-alias
     define-obsolete-face-alias
     make-obsolete
     make-obsolete-variable)
  "Compatibility alias forms forbidden before 1.0.")

(defconst nnus-style--legacy-gnus-prefix-re
  (concat
   "\\`\\("
   "gnus-\\|message-\\|mm-\\|mml-\\|nnoo-\\|nnheader-\\|"
   "nnmail-\\|nnmaildir-\\|nntp-\\|nnimap-\\|nnfolder-\\|"
   "nnmbox-\\|nnml-\\|nnmh-\\|nnbabyl-\\|nndoc-\\|nndraft-\\|"
   "nnrss-\\|nnselect-\\|nnspool-\\|nnvirtual-\\|nnweb-\\|"
   "nnagent-\\|nnir-\\|mail-source-\\|pop3-\\|smtpmail-\\|spam-"
   "\\)")
  "Symbol prefix regexp for legacy Gnus functions, vars, and faces.")

(defconst nnus-style--allowed-syms
  '(message-id)
  "Non-Gnus local parameter or core symbols exempt from prefix ban.")

(defconst nnus-style--hex-color-re
  "\\`#\\([0-9a-fA-F]\\{3\\}\\|[0-9a-fA-F]\\{6\\}\\)\\'"
  "Regexp matching literal hex RGB color strings.")

(defun nnus-style--read-forms (file)
  "Return a list of `(LINE . FORM)' pairs read from FILE."
  (let ((forms nil))
    (with-temp-buffer
      (insert-file-contents file)
      (goto-char (point-min))
      (condition-case nil
          (while t
            (skip-chars-forward " \t\n\r\f")
            (while (eq (char-after) ?\;)
              (forward-line 1)
              (skip-chars-forward " \t\n\r\f"))
            (if (eobp)
                (signal 'end-of-file nil)
              (push (cons (line-number-at-pos (point))
                          (read (current-buffer)))
                    forms)))
        (end-of-file nil)))
    (nreverse forms)))

(defun nnus-style--strip-docstring (form)
  "Return copy of top-level FORM with its docstring replaced by nil."
  (if (not (consp form))
      form
    (let ((head (car form)))
      (pcase head
        ((or 'defun 'cl-defun 'defsubst 'defmacro)
         (let ((body (nthcdr 3 form)))
           (if (and (stringp (car body)) (cdr body))
               (append (list head (nth 1 form) (nth 2 form) nil)
                       (cdr body))
             form)))
        ((or 'defcustom 'defvar 'defvar-local 'defconst 'defface)
         (if (stringp (nth 3 form))
             (append (list head (nth 1 form) (nth 2 form) nil)
                     (nthcdr 4 form))
           form))
        ('define-derived-mode
          (if (stringp (nth 4 form))
              (append (list head (nth 1 form) (nth 2 form)
                            (nth 3 form) nil)
                      (nthcdr 5 form))
            form))
        ('define-minor-mode
          (if (stringp (nth 2 form))
              (append (list head (nth 1 form) nil) (nthcdr 3 form))
            form))
        ('cl-defstruct
            (if (stringp (nth 2 form))
                (append (list head (nth 1 form) nil) (nthcdr 3 form))
              form))
        ('defvar-keymap
            (let ((rest (nthcdr 2 form))
                  (out nil))
              (while rest
                (let ((k (pop rest)))
                  (push k out)
                  (when rest
                    (let ((v (pop rest)))
                      (push (if (eq k :doc) nil v) out)))))
              (append (list head (nth 1 form)) (nreverse out))))
        (_ form)))))

(defun nnus-style--file-view-owner (base)
  "Return view prefix symbol for filename BASE, or nil."
  (cond
   ((string-prefix-p "nnus-group" base) 'group)
   ((string-prefix-p "nnus-summary" base) 'summary)
   ((string-prefix-p "nnus-article" base) 'article)
   (t nil)))

(defun nnus-style--face-view-owner (sym)
  "Return view prefix symbol for face SYM, or nil."
  (let ((name (symbol-name sym)))
    (cond
     ((string-prefix-p "nnus-group-" name) 'group)
     ((string-prefix-p "nnus-summary-" name) 'summary)
     ((string-prefix-p "nnus-article-" name) 'article)
     (t nil))))

(defun nnus-style--collect-faces (file-forms)
  "Return hash table of all `defface' symbols defined in FILE-FORMS."
  (let ((faces (make-hash-table :test 'eq)))
    (maphash
     (lambda (_base entries)
       (dolist (entry entries)
         (let ((form (cdr entry)))
           (when (and (consp form)
                      (eq (car form) 'defface)
                      (symbolp (cadr form)))
             (puthash (cadr form) t faces)))))
     file-forms)
    faces))

(defun nnus-style--check-def-name (base line form errs)
  "Validate Appendix D naming on top-level FORM in BASE at LINE.
Appends diagnostics onto ERRS."
  (when (consp form)
    (let* ((head (car form))
           (raw (cadr form))
           (sym (cond
                 ((symbolp raw) raw)
                 ((and (eq head 'cl-defstruct)
                       (consp raw)
                       (symbolp (car raw)))
                  (car raw))
                 (t nil))))
      (when (memq head nnus-style--obsolete-forms)
        (push (format "%s:%d: pre-1.0 obsolete form `%s'"
                      base line head)
              errs))
      (when sym
        (let ((name (symbol-name sym)))
          (when (and (eq head 'defface)
                     (string-suffix-p "-face" name))
            (push (format "%s:%d: defface `%s' has `-face' suffix"
                          base line name)
                  errs))
          (when (and (string-prefix-p "nnus-" name)
                     (memq head '(defcustom defvar defvar-local
                                   defconst defun cl-defun
                                   defsubst defmacro))
                     (string-match-p
                      "-\\(dir\\|fn\\|hooks\\)\\'" name))
            (push (format "%s:%d: non-GNU suffix on `%s'"
                          base line name)
                  errs))))))
  errs)

(defun nnus-style--walk-expr
    (base line form faces view-owner errs)
  "Walk evaluated code FORM in BASE at LINE collecting diagnostics.
FACES is the set of defined `defface' symbols.  VIEW-OWNER is the
owning view family of BASE.  Returns updated ERRS."
  (let ((stack (list (cons form nil))))
    (while stack
      (let* ((item (pop stack))
             (node (car item))
             (quoted (cdr item)))
        (cond
         ((stringp node)
          (when (string-match-p nnus-style--hex-color-re node)
            (push (format "%s:%d: literal hex color %S"
                          base line node)
                  errs)))
         ((symbolp node)
          (let ((name (symbol-name node)))
            (when (and (not (keywordp node))
                       (not (memq node nnus-style--allowed-syms))
                       (string-match-p
                        nnus-style--legacy-gnus-prefix-re name))
              (push (format "%s:%d: legacy Gnus symbol `%s'"
                            base line name)
                    errs))
            (when (and view-owner
                       (gethash node faces)
                       (let ((fowner (nnus-style--face-view-owner
                                      node)))
                         (and fowner (not (eq fowner view-owner)))))
              (push (format
                     "%s:%d: cross-view face `%s' used in %s module"
                     base line name view-owner)
                    errs))))
         ((vectorp node)
          (dotimes (i (length node))
            (push (cons (aref node i) quoted) stack)))
         ((consp node)
          (let ((head (car node)))
            (cond
             ((and (not quoted) (eq head 'quote))
              ;; Check quoted faces (e.g. `:inherit' or `'gnus-...')
              ;; without treating arbitrary data keys as calls.
              (let ((inner (cadr node)))
                (when (and (symbolp inner)
                           (or (gethash inner faces)
                               (string-match-p
                                nnus-style--legacy-gnus-prefix-re
                                (symbol-name inner))))
                  (push (cons inner t) stack))
                (when (consp inner)
                  (push (cons inner t) stack))))
             (t
              (when (and (not quoted)
                         (memq head nnus-style--legacy-keymap-fns))
                (push (format "%s:%d: legacy keymap API `%s'"
                              base line head)
                      errs))
              (when (and (not quoted)
                         (memq head nnus-style--obsolete-forms))
                (push (format "%s:%d: pre-1.0 obsolete form `%s'"
                              base line head)
                      errs))
              (while (consp node)
                (push (cons (car node) quoted) stack)
                (setq node (cdr node)))
              (when node
                (push (cons node quoted) stack))))))))))
  errs)

(defun nnus-style--check-hidden-buffers (base entries errs)
  "Verify files creating hidden ` *nnus-' buffers disable undo.
ENTRIES is the list of `(LINE . FORM)' pairs for BASE."
  (let ((creates-hidden nil)
        (has-disable-undo nil))
    (dolist (entry entries)
      (let ((txt (prin1-to-string (cdr entry))))
        (when (string-match-p
               "get-buffer-create \" \\*nnus-\\|generate-new-buffer \" \\*nnus-"
               txt)
          (setq creates-hidden t))
        (when (string-match-p "buffer-disable-undo" txt)
          (setq has-disable-undo t))))
    (when (and creates-hidden (not has-disable-undo))
      (push (format
             "%s: creates hidden buffer without `buffer-disable-undo'"
             base)
            errs)))
  errs)

(defun nnus-style--main (dirs)
  "Check all Emacs Lisp files under DIRS and exit non-zero on error."
  (unless dirs
    (error "Usage: check-elisp-style.el DIR [DIR...]"))
  (let ((file-forms (make-hash-table :test 'equal))
        (bases nil)
        (errs nil))
    (dolist (dir dirs)
      (dolist (f (sort (directory-files dir t "\\.el\\'") #'string<))
        (let ((base (file-name-nondirectory f)))
          (push base bases)
          (puthash base (nnus-style--read-forms f) file-forms))))
    (let ((faces (nnus-style--collect-faces file-forms)))
      (dolist (base (nreverse bases))
        (let ((entries (gethash base file-forms))
              (owner (nnus-style--file-view-owner base)))
          (setq errs (nnus-style--check-hidden-buffers
                      base entries errs))
          (dolist (entry entries)
            (let ((line (car entry))
                  (form (cdr entry)))
              (setq errs (nnus-style--check-def-name
                          base line form errs))
              (let ((code (nnus-style--strip-docstring form)))
                (setq errs (nnus-style--walk-expr
                            base line code faces owner errs))))))))
    (when errs
      (dolist (e (nreverse errs))
        (princ (format "check-elisp-style: %s\n" e)
               #'external-debugging-output))
      (kill-emacs 1))))

(nnus-style--main command-line-args-left)
(setq command-line-args-left nil)

(provide 'check-elisp-style)
;;; check-elisp-style.el ends here
