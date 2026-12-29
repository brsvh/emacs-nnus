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
;; bidirectional zero drift between the live Emacs Lisp frontend
;; (`lisp/*.el'), the split Texinfo frontend reference manuals
;; (`doc/keymaps-ref.texi', `doc/commands-ref.texi', and
;; `doc/options-faces-ref.texi'), and the compiled `nnus.info'
;; rendered in Emacs `Info-mode'.

;;; Code:

(require 'cl-lib)
(require 'info)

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

(defconst nnus-doc-sync--index-nodes
  '("KeyIdx" "CmdIdx" "VarIdx" "CptIdx")
  "Info index nodes exempt from fixed menu alignment checks.")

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

(defun nnus-doc-sync--node-text (full node-name)
  "Return text of `@node NODE-NAME' inside FULL Texinfo string."
  (let* ((hdr (format "\n@node %s\n" node-name))
         (start (string-search hdr full)))
    (when start
      (let ((end (or (string-search "\n@node " full (+ start 1))
                     (length full))))
        (substring full start end)))))

(defun nnus-doc-sync--section-text (full map-sym)
  "Extract the keymap subsection for MAP-SYM from FULL text."
  (let* ((hdr (format "(@code{%s})" (symbol-name map-sym)))
         (start (string-search hdr full)))
    (when start
      (let ((end (or (string-search "\n@subheading " full (+ start 1))
                     (string-search "\n@node " full (+ start 1))
                     (length full))))
        (substring full start end)))))

(defun nnus-doc-sync--extract-defs (text prefix &optional filter-re)
  "Extract all entries after PREFIX lines in TEXT.
When FILTER-RE is non-nil, keep only matches for FILTER-RE."
  (let ((re (concat "^" (regexp-quote prefix) " \\([^\n]+\\)$"))
        (pos 0)
        (out nil))
    (while (string-match re text pos)
      (let ((val (string-trim (match-string 1 text))))
        (setq pos (match-end 0))
        (when (or (null filter-re) (string-match-p filter-re val))
          (push val out))))
    (nreverse out)))

(defun nnus-doc-sync--check-exact
    (errors label items text prefix &optional filter-re)
  "Verify exact 1:1 correspondence of ITEMS with PREFIX in TEXT.
LABEL names the checked category.  When FILTER-RE is non-nil, only
matching documented items are considered.  Returns updated ERRORS."
  (let* ((docs (nnus-doc-sync--extract-defs text prefix filter-re))
         (counts (make-hash-table :test #'equal))
         (src-set (make-hash-table :test #'equal)))
    (dolist (d docs)
      (puthash d (1+ (gethash d counts 0)) counts))
    (dolist (item items)
      (puthash item t src-set)
      (let ((n (gethash item counts 0)))
        (cond
         ((= n 0)
          (push (format "missing %s (%s): %s" label prefix item)
                errors))
         ((> n 1)
          (push (format "duplicate %s (%s, %dx): %s"
                        label prefix n item)
                errors)))))
    (maphash
     (lambda (doc _cnt)
       (unless (gethash doc src-set)
         (push (format "stale %s (%s): %s" label prefix doc) errors)))
     counts)
    errors))

(defun nnus-doc-sync--check-keymap (errors msym km-text)
  "Verify runtime bindings of MSYM bidirectionally against KM-TEXT.
Appends diagnostics onto ERRORS and returns ERRORS."
  (let ((sec (nnus-doc-sync--section-text km-text msym)))
    (if (not sec)
        (push (format "missing keymap section: %s" msym) errors)
      (let ((live-set (make-hash-table :test #'equal))
            (doc-set (make-hash-table :test #'equal))
            (pos 0))
        (dolist (k (delete-dups
                    (nnus-doc-sync--collect-keymap
                     (nnus-doc-sync--own-keymap (symbol-value msym))
                     [])))
          (puthash (nnus-doc-sync--texi-key k) k live-set))
        (while (string-match "^@itemx? \\([^\n]+\\)$" sec pos)
          (puthash (string-trim (match-string 1 sec)) t doc-set)
          (setq pos (match-end 0)))
        (maphash
         (lambda (ek orig)
           (unless (gethash ek doc-set)
             (push (format "missing binding in %s: %s" msym orig)
                   errors)))
         live-set)
        (maphash
         (lambda (dk _v)
           (unless (gethash dk live-set)
             (push (format "stale binding in %s: %s" msym dk)
                   errors)))
         doc-set))))
  errors)

(defun nnus-doc-sync--vis-col (bol target)
  "Return rendered `Info-mode' column at TARGET from BOL."
  (let ((p bol)
        (col 0))
    (while (< p target)
      (let* ((inv (get-text-property p 'invisible))
             (hidden (and inv
                          (or (eq inv t)
                              (and (listp buffer-invisibility-spec)
                                   (memq inv
                                         buffer-invisibility-spec)))))
             (disp (get-text-property p 'display)))
        (cond
         ((and (consp disp) (eq (car disp) 'space)
               (plist-get (cdr disp) :align-to))
          (let ((spec (plist-get (cdr disp) :align-to)))
            (setq col (max col
                           (if (consp spec) (car spec) spec)))))
         ((not hidden)
          (setq col (+ col (char-width (char-after p)))))))
      (setq p (1+ p)))
    col))

(defun nnus-doc-sync--check-node-menus (node errors)
  "Verify menu alignment in current `Info-mode' buffer for NODE.
Appends diagnostics onto ERRORS and returns ERRORS."
  (save-excursion
    (goto-char (point-min))
    (when (re-search-forward "^\\* Menu:" nil t)
      (let ((raw-col nil)
            (vis-col nil))
        (forward-line 1)
        (while (not (eobp))
          (cond
           ((looking-at "^\\* \\([^:\n]+\\):")
            (let* ((label (match-string 1))
                   (bol (line-beginning-position))
                   (eol (line-end-position)))
              (when (> (string-width label) 20)
                (push (format "Info %s: menu label > 20 (%d): %s"
                              node (string-width label) label)
                      errors))
              (save-excursion
                (goto-char bol)
                (when (re-search-forward
                       "^\\* [^:\n]+\\(?:::\\|:[^.\n]+\\.\\)[ ]*"
                       eol t)
                  (let ((rc (- (point) bol))
                        (vc (nnus-doc-sync--vis-col bol (point))))
                    (if (null raw-col)
                        (setq raw-col rc
                              vis-col vc)
                      (when (/= rc raw-col)
                        (push (format
                               "Info %s: raw menu col %d != %d: %s"
                               node rc raw-col label)
                              errors))
                      (when (/= vc vis-col)
                        (push (format
                               "Info %s: vis menu col %d != %d: %s"
                               node vc vis-col label)
                              errors))))))))
           ((looking-at "^[A-Z]")
            (setq raw-col nil
                  vis-col nil)))
          (forward-line 1)))))
  errors)

(defun nnus-doc-sync--check-info (info-file errors)
  "Verify every node of compiled INFO-FILE in real `Info-mode'.
Appends diagnostics onto ERRORS and returns ERRORS."
  (let ((buf-name "*nnus-doc-sync-info*")
        (visited (make-hash-table :test #'equal))
        (queue (list "Top"))
        (count 0))
    (info (expand-file-name info-file) buf-name)
    (with-current-buffer buf-name
      (while queue
        (let ((node (pop queue)))
          (unless (gethash node visited)
            (puthash node t visited)
            (setq count (1+ count))
            (condition-case err
                (progn
                  (Info-goto-node node)
                  (let* ((idx-p (member node
                                        nnus-doc-sync--index-nodes))
                         (bol (point-min))
                         (eol (save-excursion
                                (goto-char (point-min))
                                (line-end-position)))
                         (hdr (buffer-substring-no-properties bol eol)))
                    (when (> (string-width hdr) 80)
                      (push (format "Info %s: header > 80 (%d): %s"
                                    node (string-width hdr) hdr)
                            errors))
                    (unless idx-p
                      (save-excursion
                        (goto-char (point-min))
                        (when (search-forward "\t" nil t)
                          (push (format "Info %s: hard TAB found" node)
                                errors)))
                      (setq errors
                            (nnus-doc-sync--check-node-menus
                             node errors)))
                    (save-excursion
                      (goto-char (point-min))
                      (while (re-search-forward
                              "^\\* \\([^:\n]+\\):\\(?::\\| *\\([^.\n,]+\\)\\.\\)"
                              nil t)
                        (let ((target (or (match-string 2)
                                          (match-string 1))))
                          (when (and target
                                     (not (string-prefix-p "(" target)))
                            (push (string-trim target) queue)))))))
              (error
               (push (format "Info %s: navigation error: %S" node err)
                     errors)))))))
    (when (< count 10)
      (push (format "Info check visited too few nodes: %d" count)
            errors))
    errors))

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

(defun nnus-doc-sync--run (lisp-dir doc-dir &optional info-file)
  "Verify LISP-DIR symbols and keymaps against DOC-DIR manuals.
When INFO-FILE is non-nil, also inspect every node in `Info-mode'."
  (let* ((el-files (sort (directory-files lisp-dir nil "\\`[^.].*\\.el\\'")
                         #'string<))
         (km-text (nnus-doc-sync--read-file
                   (expand-file-name "keymaps-ref.texi" doc-dir)))
         (mod-node (or (nnus-doc-sync--node-text km-text "Modules") ""))
         (modes-node (or (nnus-doc-sync--node-text km-text "Modes") ""))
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
    (setq errors (nnus-doc-sync--check-exact
                  errors "module" el-files mod-node "@item" "\\.el\\'"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "mode" modes modes-node "@item"
                  "\\`nnus-.*-mode\\'"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "keymap" keymaps modes-node "@item"
                  "\\`nnus-.*-map\\'"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "defcustom" customs opt-text "@defopt"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "defcustom (manual-wide)" customs all-texi
                  "@defopt"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "defface" faces opt-text "@defvr Face"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "hook" hooks opt-text "@defvar"))
    (setq errors (nnus-doc-sync--check-exact
                  errors "command" commands cmd-text "@deffn Command"))
    (dolist (msym nnus-doc-sync--runtime-maps)
      (setq errors (nnus-doc-sync--check-keymap errors msym km-text)))
    (when info-file
      (setq errors (nnus-doc-sync--check-info info-file errors)))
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
  (unless (memq (length args) '(2 3))
    (princ "Usage: check-doc-sync.el LISP-DIR DOC-DIR [INFO-FILE]\n"
           #'external-debugging-output)
    (kill-emacs 2))
  (nnus-doc-sync--run (nth 0 args) (nth 1 args) (nth 2 args)))

(provide 'check-doc-sync)
;;; check-doc-sync.el ends here
