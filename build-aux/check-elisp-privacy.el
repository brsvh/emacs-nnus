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
;; enforce module encapsulation and dependency layering:
;;
;; 1. Zero cross-file references to `--' private symbols.
;; 2. Zero circular `require' dependencies among `nnus*' modules.
;; 3. Combined `require' + `declare-function' + `autoload' graph:
;;    lower-layer/shared modules cannot reference view modules,
;;    same-view internal cycles are forbidden, and peer-view handoff
;;    edges are bounded by an explicit audited allowlist and ratchet.
;; 4. Zero duplicate `provide' or duplicate `require' forms per file.

;;; Code:

(require 'cl-lib)
(require 'seq)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(defconst nnus-privacy--lower-modules
  '(nnus-util
    nnus-faces
    nnus-render
    nnus-render-glyphs
    nnus-ipc
    nnus-window
    nnus-mime)
  "Lower-layer and shared modules forbidden from referencing views.")

(defconst nnus-privacy--view-modules
  '(nnus
    nnus-group
    nnus-group-core
    nnus-group-format
    nnus-group-ops
    nnus-topic
    nnus-summary
    nnus-summary-core
    nnus-summary-format
    nnus-summary-viewport
    nnus-summary-marks
    nnus-summary-ops
    nnus-summary-article
    nnus-summary-refer
    nnus-article
    nnus-article-view
    nnus-article-format
    nnus-article-widgets
    nnus-article-wash
    nnus-article-html
    nnus-server
    nnus-browse
    nnus-agent
    nnus-category
    nnus-search)
  "Top-level and view-layer modules.")

(defconst nnus-privacy--peer-handoff-allowlist
  '((nnus-group . nnus-summary)
    (nnus-article . nnus-summary)
    (nnus-summary . nnus-group))
  "Audited peer-view `declare-function'/`autoload' handoff edges.")

(defconst nnus-privacy--lazy-view-allowlist
  '((nnus-browse . nnus-summary)
    (nnus-group . nnus-agent)
    (nnus-group . nnus-browse)
    (nnus-group . nnus-category)
    (nnus-group . nnus-search)
    (nnus-group . nnus-server)
    (nnus-group . nnus-topic)
    (nnus-server . nnus-agent)
    (nnus-server . nnus-search)
    (nnus-summary . nnus-agent)
    (nnus-summary . nnus-search))
  "Audited acyclic lazy-load `declare-function'/`autoload' view edges.")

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

(defun nnus-privacy--module-sym (raw)
  "Return normalized `nnus*' module symbol for RAW string or symbol."
  (let ((name (cond
               ((stringp raw)
                (file-name-sans-extension
                 (file-name-nondirectory raw)))
               ((symbolp raw) (symbol-name raw))
               (t nil))))
    (when (and name (string-prefix-p "nnus" name))
      (intern name))))

(defun nnus-privacy--view-family (mod)
  "Return view family symbol for MOD, or nil for non-multi-file views."
  (let ((name (symbol-name mod)))
    (cond
     ((or (string= name "nnus-group")
          (string-prefix-p "nnus-group-" name))
      'group)
     ((or (string= name "nnus-summary")
          (string-prefix-p "nnus-summary-" name))
      'summary)
     ((or (string= name "nnus-article")
          (string-prefix-p "nnus-article-" name))
      'article)
     (t nil))))

(defun nnus-privacy--check-dups (base forms)
  "Return duplicate `provide'/`require' diagnostics for BASE in FORMS."
  (let ((seen-prov (make-hash-table :test 'eq))
        (seen-req (make-hash-table :test 'eq))
        (errs nil))
    (dolist (form forms)
      (when (consp form)
        (let ((head (car form))
              (arg (cadr form)))
          (when (and (eq head 'provide)
                     (consp arg)
                     (eq (car arg) 'quote)
                     (symbolp (cadr arg)))
            (let ((feat (cadr arg)))
              (if (gethash feat seen-prov)
                  (push (format "%s: duplicate (provide '%s)"
                                base feat)
                        errs)
                (puthash feat t seen-prov))))
          (when (and (eq head 'require)
                     (consp arg)
                     (eq (car arg) 'quote)
                     (symbolp (cadr arg)))
            (let ((feat (cadr arg)))
              (if (gethash feat seen-req)
                  (push (format "%s: duplicate (require '%s)"
                                base feat)
                        errs)
                (puthash feat t seen-req)))))))
    (nreverse errs)))

(defun nnus-privacy--walk-form
    (root base defs reqs decls cross)
  "Walk ROOT from BASE recording requires, decls, and private refs.
DEFS maps symbols to owning filenames.  REQS maps features to
required `nnus*' features.  DECLS maps features to `declare-function'
and `autoload' target `nnus*' features.  CROSS records cross-file
`--' references."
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
             ((eq head 'declare-function)
              (let ((dep (nnus-privacy--module-sym (nth 2 form))))
                (when (and dep (not (eq dep feat)))
                  (cl-pushnew dep (gethash feat decls)))))
             ((eq head 'autoload)
              (let ((dep (nnus-privacy--module-sym (nth 2 form))))
                (when (and dep (not (eq dep feat)))
                  (cl-pushnew dep (gethash feat decls)))))
             ((and (eq head 'defvar) (= (length form) 2)) nil)
             ((and (eq head 'require)
                   (consp (cadr form))
                   (eq (car (cadr form)) 'quote)
                   (symbolp (cadr (cadr form))))
              (let* ((dep (cadr (cadr form)))
                     (name (symbol-name dep)))
                (when (and (string-prefix-p "nnus" name)
                           (not (eq dep feat)))
                  (cl-pushnew dep (gethash feat reqs)))))
             (t
              (while (consp form)
                (push (car form) stack)
                (setq form (cdr form)))
              (when form
                (push form stack)))))))))))

(defun nnus-privacy--find-cycles (graph)
  "Return a list of directed cycles found in adjacency table GRAPH."
  (let ((state (make-hash-table :test 'eq))
        (cycles nil))
    (cl-labels
        ((dfs (node stack)
           (puthash node 'visiting state)
           (dolist (next (gethash node graph))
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
               graph))
    cycles))

(defun nnus-privacy--check-graph-rules
    (reqs decls max-handoffs)
  "Check layering, same-view cycles, and peer-handoff ratchet.
REQS holds `require' edges and DECLS holds `declare-function' or
`autoload' edges.  MAX-HANDOFFS caps allowed peer-view edges.
Returns a list of error strings."
  (let ((errs nil)
        (combined (make-hash-table :test 'eq))
        (handoffs nil))
    (maphash
     (lambda (src deps)
       (dolist (dst deps)
         (cl-pushnew dst (gethash src combined))
         (when (and (memq src nnus-privacy--lower-modules)
                    (memq dst nnus-privacy--view-modules))
           (push (format "lower-layer require to view: %s -> %s"
                         src dst)
                 errs))))
     reqs)
    (maphash
     (lambda (src deps)
       (dolist (dst deps)
         (cl-pushnew dst (gethash src combined))
         (let ((edge (cons src dst)))
           (cond
            ((and (memq src nnus-privacy--lower-modules)
                  (memq dst nnus-privacy--view-modules))
             (push (format "lower-layer declare/autoload to view: %s -> %s"
                           src dst)
                   errs))
            ((member edge nnus-privacy--peer-handoff-allowlist)
             (cl-pushnew edge handoffs :test #'equal))
            ((member edge nnus-privacy--lazy-view-allowlist) nil)
            ((not (memq dst (gethash src reqs)))
             (push (format
                    "unaudited declare-function/autoload edge: %s -> %s"
                    src dst)
                   errs))))))
     decls)
    ;; Check same-view internal cycles on combined graph.
    (dolist (fam '(group summary article))
      (let ((sub (make-hash-table :test 'eq)))
        (maphash
         (lambda (src deps)
           (when (eq (nnus-privacy--view-family src) fam)
             (dolist (dst deps)
               (when (eq (nnus-privacy--view-family dst) fam)
                 (cl-pushnew dst (gethash src sub))))))
         combined)
        (dolist (cyc (nnus-privacy--find-cycles sub))
          (push (format "same-view (%s) combined cycle: %S" fam cyc)
                errs))))
    (when (> (length handoffs) max-handoffs)
      (push (format "peer handoff edges %d exceed ratchet %d: %S"
                    (length handoffs) max-handoffs handoffs)
            errs))
    (nreverse errs)))

(defun nnus-privacy--main (args)
  "Parse command-line ARGS and run privacy and layering checks."
  (let ((max-pairs 0)
        (max-cycles 0)
        (max-handoffs (length nnus-privacy--peer-handoff-allowlist))
        (dirs nil))
    (while args
      (let ((arg (pop args)))
        (cond
         ((equal arg "--max-cross-pairs")
          (setq max-pairs (string-to-number (or (pop args) "0"))))
         ((equal arg "--max-cycles")
          (setq max-cycles (string-to-number (or (pop args) "0"))))
         ((equal arg "--max-peer-handoffs")
          (setq max-handoffs (string-to-number (or (pop args) "0"))))
         ((equal arg "--") nil)
         (t (push arg dirs)))))
    (setq dirs (nreverse dirs))
    (unless dirs
      (error "Usage: check-elisp-privacy.el [OPTS] DIR"))
    (let ((files nil)
          (file-forms (make-hash-table :test 'equal))
          (defs (make-hash-table :test 'eq))
          (reqs (make-hash-table :test 'eq))
          (decls (make-hash-table :test 'eq))
          (cross (make-hash-table :test 'equal))
          (dup-errs nil))
      (dolist (dir dirs)
        (dolist (f (sort (directory-files dir t "\\.el\\'") #'string<))
          (push f files)))
      (setq files (nreverse files))
      (dolist (f files)
        (let ((base (file-name-nondirectory f))
              (forms (nnus-privacy--read-forms f)))
          (puthash base forms file-forms)
          (nnus-privacy--record-defs base forms defs)
          (setq dup-errs
                (nconc dup-errs
                       (nnus-privacy--check-dups base forms)))))
      (maphash
       (lambda (base forms)
         (dolist (form forms)
           (nnus-privacy--walk-form
            form base defs reqs decls cross)))
       file-forms)
      (let* ((pair-count (hash-table-count cross))
             (cycles (nnus-privacy--find-cycles reqs))
             (cycle-count (length cycles))
             (graph-errs (nnus-privacy--check-graph-rules
                          reqs decls max-handoffs))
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
        (dolist (e (append dup-errs graph-errs))
          (setq failed t)
          (princ (format "check-elisp-privacy: %s\n" e)
                 #'external-debugging-output))
        (when failed
          (kill-emacs 1))))))

(nnus-privacy--main command-line-args-left)
(setq command-line-args-left nil)

(provide 'check-elisp-privacy)
;;; check-elisp-privacy.el ends here
