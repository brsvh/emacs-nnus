;;; check-elisp-privacy.el --- Check Elisp privacy and cycles -*- lexical-binding: t; -*-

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

;; Inspect Emacs Lisp source directories using the native reader to
;; detect cross-file references to `--' private symbols and circular
;; `require' dependencies among `nnus*' modules.

;;; Code:

(require 'cl-lib)
(require 'seq)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(defun nnus-privacy--read-forms (file)
  "Return a list of all top-level Lisp forms read from FILE."
  (let ((forms nil))
    (with-temp-buffer
      (insert-file-contents file)
      (goto-char (point-min))
      (condition-case nil
          (while t
            (push (read (current-buffer)) forms))
        (end-of-file nil)))
    (nreverse forms)))

(defun nnus-privacy--record-defs (base forms defs)
  "Record top-level definitions from FORMS in BASE into table DEFS."
  (dolist (form forms)
    (when (consp form)
      (let ((head (car form))
            (sym (cadr form)))
        (when (symbolp sym)
          (cond
           ((memq head '(defun cl-defun defsubst defmacro
                               defvar-local defcustom defconst
                               defvar-keymap defface
                               define-derived-mode define-minor-mode))
            (puthash sym base defs))
           ((and (eq head 'defvar) (> (length form) 2))
            (puthash sym base defs))))))))

(defun nnus-privacy--walk-form (root base defs reqs cross)
  "Walk ROOT from file BASE collecting requires and private accesses.
DEFS maps defined symbols to owning filenames.  REQS maps owning
feature symbols to required `nnus*' features.  CROSS maps
`(BASE . SYM)' pairs to owning filenames."
  (let ((stack (list root))
        (feat (intern (file-name-sans-extension base))))
    (while stack
      (let ((form (pop stack)))
        (cond
         ((symbolp form)
          (let ((owner (gethash form defs)))
            (when (and owner
                       (string-match-p "--" (symbol-name form))
                       (not (equal owner base)))
              (puthash (cons base form) owner cross))))
         ((vectorp form)
          (dotimes (i (length form))
            (push (aref form i) stack)))
         ((consp form)
          (let ((head (car form)))
            (cond
             ((memq head '(declare-function autoload)) nil)
             ((and (eq head 'defvar) (= (length form) 2)) nil)
             ((and (eq head 'require)
                   (consp (cadr form))
                   (eq (car (cadr form)) 'quote)
                   (symbolp (cadr (cadr form))))
              (let* ((dep (cadr (cadr form)))
                     (name (symbol-name dep)))
                (when (string-prefix-p "nnus" name)
                  (cl-pushnew dep (gethash feat reqs)))))
             (t
              (while (consp form)
                (push (car form) stack)
                (setq form (cdr form)))
              (when form
                (push form stack)))))))))))

(defun nnus-privacy--find-cycles (reqs)
  "Return a list of directed cycles found in dependency table REQS."
  (let ((state (make-hash-table :test 'eq))
        (cycles nil))
    (cl-labels
        ((dfs (node stack)
           (puthash node 'visiting state)
           (dolist (next (gethash node reqs))
             (let ((st (gethash next state)))
               (cond
                ((eq st 'visiting)
                 (push (cons next (reverse (cons node stack))) cycles))
                ((null st)
                 (dfs next (cons node stack))))))
           (puthash node 'done state)))
      (maphash (lambda (node _deps)
                 (unless (gethash node state)
                   (dfs node nil)))
               reqs))
    cycles))

(defun nnus-privacy--main (args)
  "Parse command-line ARGS and run privacy and cycle checks."
  (let ((max-pairs 0)
        (max-cycles 0)
        (dirs nil))
    (while args
      (let ((arg (pop args)))
        (cond
         ((equal arg "--max-cross-pairs")
          (setq max-pairs (string-to-number (or (pop args) "0"))))
         ((equal arg "--max-cycles")
          (setq max-cycles (string-to-number (or (pop args) "0"))))
         ((equal arg "--") nil)
         (t (push arg dirs)))))
    (setq dirs (nreverse dirs))
    (unless dirs
      (error "Usage: check-elisp-privacy.el [OPTS] DIR"))
    (let ((files nil)
          (file-forms (make-hash-table :test 'equal))
          (defs (make-hash-table :test 'eq))
          (reqs (make-hash-table :test 'eq))
          (cross (make-hash-table :test 'equal)))
      (dolist (dir dirs)
        (dolist (f (sort (directory-files dir t "\\.el\\'") #'string<))
          (push f files)))
      (setq files (nreverse files))
      (dolist (f files)
        (let ((base (file-name-nondirectory f))
              (forms (nnus-privacy--read-forms f)))
          (puthash base forms file-forms)
          (nnus-privacy--record-defs base forms defs)))
      (maphash
       (lambda (base forms)
         (dolist (form forms)
           (nnus-privacy--walk-form form base defs reqs cross)))
       file-forms)
      (let* ((pair-count (hash-table-count cross))
             (cycles (nnus-privacy--find-cycles reqs))
             (cycle-count (length cycles))
             (failed nil))
        (when (> pair-count max-pairs)
          (setq failed t)
          (princ
           (format
            "check-elisp-privacy: %d cross-file `--' pairs (max %d)\n"
            pair-count max-pairs)
           #'external-debugging-output)
          (maphash
           (lambda (k owner)
             (princ (format "  %s -> %s (%s)\n"
                            (car k) owner (cdr k))
                    #'external-debugging-output))
           cross))
        (when (> cycle-count max-cycles)
          (setq failed t)
          (princ
           (format
            "check-elisp-privacy: %d require cycle(s) (max %d)\n"
            cycle-count max-cycles)
           #'external-debugging-output)
          (dolist (cyc cycles)
            (princ (format "  cycle: %S\n" cyc)
                   #'external-debugging-output)))
        (when failed
          (kill-emacs 1))))))

(nnus-privacy--main command-line-args-left)
(setq command-line-args-left nil)

(provide 'check-elisp-privacy)
;;; check-elisp-privacy.el ends here
