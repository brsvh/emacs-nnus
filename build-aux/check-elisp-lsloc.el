;;; check-elisp-lsloc.el --- Parser-based Elisp LSLOC gate -*- lexical-binding: t; -*-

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

;; Measure parser-based Logical SLOC (LSLOC) for Emacs Lisp files
;; under `lisp/' using the native Lisp reader (`read' and
;; `parse-partial-sexp').  Counts executable and declarative code
;; lines only, excluding comments, blank lines, and docstrings.

;;; Code:

(require 'cl-lib)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(defun nnus-lsloc--docstring-range (start head form)
  "Return `(BEG . END)' buffer positions for FORM docstring, or nil.
START is the opening paren position of FORM, headed by HEAD."
  (save-excursion
    (goto-char start)
    (let ((idx (pcase head
                 ((or 'defun 'cl-defun 'defsubst 'defmacro)
                  (let ((body (nthcdr 3 form)))
                    (when (and (stringp (car body)) (cdr body)) 3)))
                 ((or 'defcustom 'defvar 'defvar-local 'defconst
                      'defface)
                  (when (stringp (nth 3 form)) 3))
                 ('define-derived-mode
                   (when (stringp (nth 4 form)) 4))
                 ('define-minor-mode
                   (when (stringp (nth 2 form)) 2))
                 ('cl-defstruct
                     (when (stringp (nth 2 form)) 2))
                 (_ nil))))
      (cond
       (idx
        (down-list 1)
        (dotimes (_ idx)
          (forward-sexp 1))
        (forward-comment (point-max))
        (let ((beg (point)))
          (forward-sexp 1)
          (cons beg (point))))
       ((eq head 'defvar-keymap)
        (down-list 1)
        (forward-sexp 2)
        (let ((found nil))
          (while (and (not found) (not (looking-at-p "[ \t\n\r]*)")))
            (forward-comment (point-max))
            (let ((beg (point)))
              (forward-sexp 1)
              (let ((tok (buffer-substring-no-properties beg (point))))
                (forward-comment (point-max))
                (let ((vbeg (point)))
                  (forward-sexp 1)
                  (when (string= tok ":doc")
                    (setq found (cons vbeg (point))))))))
          found))
       (t nil)))))

(defun nnus-lsloc--count-lines (beg end doc-ranges)
  "Count logical code lines between BEG and END excluding DOC-RANGES."
  (let ((count 0))
    (save-excursion
      (goto-char beg)
      (beginning-of-line)
      (while (< (point) end)
        (let* ((lbeg (point))
               (lend (line-end-position))
               (line (buffer-substring-no-properties lbeg lend))
               (trimmed (string-trim line)))
          (unless (or (string-empty-p trimmed)
                      (string-prefix-p ";" trimmed))
            (let* ((nbeg (save-excursion
                           (goto-char lbeg)
                           (skip-chars-forward " \t")
                           (point)))
                   (nend (save-excursion
                           (goto-char lend)
                           (skip-chars-backward " \t)")
                           (point)))
                   (in-doc (cl-some
                            (lambda (r)
                              (and (>= nbeg (car r))
                                   (<= nend (cdr r))))
                            doc-ranges)))
              (unless in-doc
                (setq count (1+ count))))))
        (forward-line 1)))
    count))

(defun nnus-lsloc--check-file (file max-file max-fn)
  "Check FILE against MAX-FILE and MAX-FN LSLOC ceilings.
Returns a list of error strings."
  (let ((base (file-name-nondirectory file))
        (errs nil)
        (doc-ranges nil)
        (fns nil))
    (with-temp-buffer
      (insert-file-contents file)
      (emacs-lisp-mode)
      (goto-char (point-min))
      (condition-case nil
          (while t
            (forward-comment (point-max))
            (if (eobp)
                (signal 'end-of-file nil)
              (let* ((start (point))
                     (line (line-number-at-pos start))
                     (form (read (current-buffer)))
                     (end (point)))
                (when (consp form)
                  (let* ((head (car form))
                         (dr (nnus-lsloc--docstring-range
                              start head form)))
                    (when dr
                      (push dr doc-ranges))
                    (when (memq head '(defun cl-defun defsubst))
                      (push (list (cadr form) line start end
                                  (when dr (list dr)))
                            fns)))))))
        (end-of-file nil))
      (let ((floc (nnus-lsloc--count-lines
                   (point-min) (point-max) doc-ranges)))
        (when (> floc max-file)
          (push (format "%s: %d LSLOC exceeds file budget %d"
                        base floc max-file)
                errs)))
      (dolist (fn (nreverse fns))
        (let* ((name (nth 0 fn))
               (line (nth 1 fn))
               (beg (nth 2 fn))
               (end (nth 3 fn))
               (dr (nth 4 fn))
               (loc (nnus-lsloc--count-lines beg end dr)))
          (when (> loc max-fn)
            (push (format
                   "%s:%d: (%s): %d LSLOC exceeds defun budget %d"
                   base line name loc max-fn)
                  errs)))))
    (nreverse errs)))

(defun nnus-lsloc--main (args)
  "Parse ARGS and check Elisp file and defun LSLOC budgets."
  (let ((max-file 1200)
        (max-fn 100)
        (dirs nil)
        (errs nil))
    (while args
      (let ((arg (pop args)))
        (cond
         ((equal arg "--max-file")
          (setq max-file (string-to-number (or (pop args) "1200"))))
         ((equal arg "--max-fn")
          (setq max-fn (string-to-number (or (pop args) "100"))))
         ((equal arg "--") nil)
         (t (push arg dirs)))))
    (setq dirs (nreverse dirs))
    (unless dirs
      (error "Usage: check-elisp-lsloc.el [OPTS] DIR [DIR...]"))
    (dolist (dir dirs)
      (dolist (f (sort (directory-files dir t "\\.el\\'") #'string<))
        (setq errs (nconc errs
                          (nnus-lsloc--check-file
                           f max-file max-fn)))))
    (when errs
      (dolist (e errs)
        (princ (format "check-elisp-lsloc: %s\n" e)
               #'external-debugging-output))
      (kill-emacs 1))))

(nnus-lsloc--main command-line-args-left)
(setq command-line-args-left nil)

(provide 'check-elisp-lsloc)
;;; check-elisp-lsloc.el ends here
