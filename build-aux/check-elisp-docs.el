;;; check-elisp-docs.el --- Verify Elisp docstring quality -*- lexical-binding: t; -*-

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

;; Inspect Emacs Lisp sources under `lisp/' using the native Lisp
;; reader to enforce project documentation standards that `checkdoc'
;; alone does not verify:
;;
;; 1. Every module carries a substantive `;;; Commentary:' header
;;    (at least 4 non-empty lines).
;; 2. Every top-level definition (functions, commands, options,
;;    variables, constants, faces, keymaps, modes, and structs) has
;;    a non-empty docstring.
;; 3. Interactive commands accepting prefix arguments document their
;;    prefix behavior; interactive commands dispatching async daemon
;;    jobs document non-blocking/background behavior.
;; 4. Backtick-quoted `nnus-*' symbol references in docstrings resolve
;;    to defined or autoloaded symbols (zero dangling cross-refs).

;;; Code:

(require 'cl-lib)
(require 'seq)
(require 'subr-x)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(defvar nnus-doc-check--min-commentary-lines 4
  "Minimum non-empty comment lines required in `;;; Commentary:'.")

(defvar nnus-doc-check--known-external-syms
  '(nnus-user-agent
    nnus-article-mime-button-map
    nnus-article-url-button-map
    nnus-gid
    nnus-tid
    nnus-role
    nnus-mime-charset
    nnus-summary-rows)
  "Known text-property, window parameter, widget, or MUA symbols.")

(defun nnus-doc-check--read-forms (file)
  "Return `(COMMENTARY-LINES . FORMS)' read from FILE."
  (let ((forms nil)
        (comm-lines 0))
    (with-temp-buffer
      (insert-file-contents file)
      (goto-char (point-min))
      (when (re-search-forward "^;;; Commentary:[ \t]*$" nil t)
        (let* ((beg (line-beginning-position 2))
               (end (if (re-search-forward "^;;; Code:[ \t]*$" nil t)
                        (line-beginning-position)
                      (point-max)))
               (chunk (buffer-substring-no-properties beg end)))
          (dolist (line (split-string chunk "\n"))
            (let ((trimmed (string-trim line)))
              (when (and (string-prefix-p ";" trimmed)
                         (not (string-empty-p
                               (string-trim
                                (replace-regexp-in-string
                                 "^;+" "" trimmed)))))
                (setq comm-lines (1+ comm-lines)))))))
      (goto-char (point-min))
      (condition-case nil
          (while t
            (push (cons (line-number-at-pos (point))
                        (read (current-buffer)))
                  forms))
        (end-of-file nil)))
    (cons comm-lines (nreverse forms))))

(defun nnus-doc-check--extract-doc (head form)
  "Return docstring string for top-level FORM headed by HEAD, or nil."
  (pcase head
    ((or 'defun 'cl-defun 'defsubst 'defmacro)
     (let ((body (nthcdr 3 form)))
       (when (and (stringp (car body)) (cdr body))
         (car body))))
    ((or 'defcustom 'defvar 'defvar-local 'defconst 'defface)
     (let ((cand (nth 3 form)))
       (when (stringp cand) cand)))
    ('defvar-keymap
        (plist-get (nthcdr 2 form) :doc))
    ('define-derived-mode
      (let ((cand (nth 4 form)))
        (when (stringp cand) cand)))
    ('define-minor-mode
      (let ((cand (nth 2 form)))
        (when (stringp cand) cand)))
    ('cl-defstruct
        (let ((cand (nth 2 form)))
          (when (stringp cand) cand)))
    (_ nil)))

(defun nnus-doc-check--interactive-form (body)
  "Return the `interactive' form near the start of BODY, or nil."
  (let ((rest body)
        (found nil))
    (while (and rest (not found))
      (let ((el (car rest)))
        (cond
         ((stringp el) (setq rest (cdr rest)))
         ((and (consp el) (eq (car el) 'declare))
          (setq rest (cdr rest)))
         ((and (consp el) (eq (car el) 'interactive))
          (setq found el))
         (t (setq rest nil)))))
    found))

(defun nnus-doc-check--record-symbols (forms syms)
  "Record symbols defined or autoloaded in FORMS into hash table SYMS."
  (dolist (entry forms)
    (let ((form (cdr entry)))
      (when (consp form)
        (let ((head (car form))
              (raw (cadr form)))
          (cond
           ((eq head 'autoload)
            (when (and (consp raw)
                       (eq (car raw) 'quote)
                       (symbolp (cadr raw)))
              (puthash (cadr raw) t syms)))
           ((eq head 'cl-defstruct)
            (let* ((spec (if (consp raw) raw (list raw)))
                   (name (car spec))
                   (opts (cdr spec))
                   (ctor (cadr (assq :constructor opts)))
                   (pref (or (cadr (assq :conc-name opts))
                             (format "%s-" name))))
              (when (symbolp name)
                (puthash name t syms)
                (puthash (intern (format "make-%s" name)) t syms)
                (puthash (intern (format "%s-p" name)) t syms)
                (when (symbolp ctor)
                  (puthash ctor t syms))
                (dolist (slot (nthcdr 2 form))
                  (let ((sname (cond
                                ((symbolp slot) slot)
                                ((consp slot) (car slot))
                                (t nil))))
                    (when (symbolp sname)
                      (puthash (intern (format "%s%s" pref sname))
                               t syms)))))))
           ((symbolp raw)
            (when (memq head
                        '(defun cl-defun defsubst defmacro
                                defcustom defface defvar defvar-local
                                defconst defvar-keymap defgroup
                                define-derived-mode define-minor-mode))
              (puthash raw t syms)
              (when (memq head '(define-derived-mode
                                  define-minor-mode))
                (puthash (intern (format "%s-hook" raw)) t syms)
                (puthash (intern (format "%s-map" raw)) t syms))))))))))

(defun nnus-doc-check--check-refs (base line name doc syms errors)
  "Check backtick-quoted `nnus-*' references in DOC against SYMS.
Accumulate diagnostics referencing BASE, LINE, and NAME into ERRORS."
  (let ((pos 0))
    (while (string-match "`\\(nnus-[a-z0-9-]+\\)'" doc pos)
      (let* ((ref (match-string 1 doc))
             (sym (intern ref)))
        (setq pos (match-end 0))
        (unless (or (gethash sym syms)
                    (memq sym nnus-doc-check--known-external-syms)
                    (string-suffix-p "-" ref)
                    (string-suffix-p ".el" ref)
                    ;; Ignore literal CLI subcommands or file names.
                    (member ref '("nnus-env" "nnus-ping" "nnus-el")))
          (push (format
                 "%s:%d: (%s): dangling docstring symbol `%s'"
                 base line name ref)
                errors)))))
  errors)

(defun nnus-doc-check--check-file (base comm-lines forms syms)
  "Validate docs for BASE (with COMM-LINES Commentary) over FORMS.
Resolve cross-references against SYMS and return a list of errors."
  (let ((errors nil))
    (when (< comm-lines nnus-doc-check--min-commentary-lines)
      (push (format
             "%s: `;;; Commentary:' has %d lines (need >= %d)"
             base comm-lines nnus-doc-check--min-commentary-lines)
            errors))
    (dolist (entry forms)
      (let* ((line (car entry))
             (form (cdr entry)))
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
            (when (and sym
                       (memq head
                             '(defun cl-defun defsubst defmacro
                                     defcustom defface defvar defvar-local
                                     defconst defvar-keymap
                                     define-derived-mode define-minor-mode
                                     cl-defstruct))
                       (not (and (eq head 'defvar)
                                 (= (length form) 2))))
              (let* ((name (symbol-name sym))
                     (priv (string-match-p "--" name))
                     (doc (nnus-doc-check--extract-doc head form)))
                (if (or (null doc)
                        (string-empty-p (string-trim doc)))
                    (push (format "%s:%d: (%s): missing docstring"
                                  base line name)
                          errors)
                  (setq errors
                        (nnus-doc-check--check-refs
                         base line name doc syms errors))
                  (when (and (not priv)
                             (memq head '(defun cl-defun defsubst)))
                    (when-let* ((inter
                                 (nnus-doc-check--interactive-form
                                  (nthcdr 3 form))))
                      (let* ((text (prin1-to-string form))
                             (ispec (cadr inter))
                             (takes-prefix
                              (or (and (stringp ispec)
                                       (seq-some
                                        (lambda (part)
                                          (string-match-p
                                           "\\`[*@^]*[Pp]\\'" part))
                                        (split-string ispec "\n")))
                                  (and (consp ispec)
                                       (string-match-p
                                        "current-prefix-arg\\|prefix-numeric-value"
                                        (prin1-to-string ispec)))))
                             (uses-async
                              (string-match-p
                               "ipc-request-async\\|ipc-call-async\\|wait-job\\|track-job\\|job-started\\|:job"
                               text)))
                        (when (and takes-prefix
                                   (not
                                    (string-match-p
                                     "\\(prefix\\|C-u\\|ARG\\|COUNT\\|numeric\\|negative\\|LEVEL\\|Nth\\|LINES\\|N \\)"
                                     doc)))
                          (push
                           (format
                            "%s:%d: (%s): prefix command lacks prefix doc"
                            base line name)
                           errors))
                        (when (and uses-async
                                   (not
                                    (string-match-p
                                     "\\(async\\|background\\|non-blocking\\|job\\)"
                                     doc)))
                          (push
                           (format
                            "%s:%d: (%s): async command lacks background doc"
                            base line name)
                           errors))))))))))))
    (nreverse errors)))

(defun nnus-doc-check--main (dirs)
  "Check all Emacs Lisp files under DIRS and exit non-zero on failure."
  (unless dirs
    (error "Usage: check-elisp-docs.el DIR [DIR...]"))
  (let ((files nil)
        (parsed nil)
        (syms (make-hash-table :test 'eq))
        (all-errors nil))
    (dolist (dir dirs)
      (dolist (f (sort (directory-files dir t "\\.el\\'") #'string<))
        (push f files)))
    (setq files (nreverse files))
    (dolist (f files)
      (let* ((base (file-name-nondirectory f))
             (res (nnus-doc-check--read-forms f)))
        (nnus-doc-check--record-symbols (cdr res) syms)
        (push (list base (car res) (cdr res)) parsed)))
    (dolist (item (nreverse parsed))
      (let ((errs (nnus-doc-check--check-file
                   (nth 0 item) (nth 1 item) (nth 2 item) syms)))
        (setq all-errors (nconc all-errors errs))))
    (when all-errors
      (dolist (e all-errors)
        (princ (format "check-elisp-docs: %s\n" e)
               #'external-debugging-output))
      (kill-emacs 1))))

(nnus-doc-check--main command-line-args-left)
(setq command-line-args-left nil)

(provide 'check-elisp-docs)
;;; check-elisp-docs.el ends here
