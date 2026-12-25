;;; check-elisp.el --- Batch byte-compile and checkdoc gate -*- lexical-binding: t; -*-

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

;; Verify that every Emacs Lisp file passed on the command line
;; byte-compiles with zero warnings and passes `checkdoc'.

;;; Code:

(require 'bytecomp)
(require 'checkdoc)
(require 'subr-x)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(let ((files command-line-args-left)
      (failed nil))
  (setq command-line-args-left nil)
  (unless files
    (error "No Emacs Lisp files specified"))
  (dolist (file files)
    (let* ((elc (make-temp-file "nnus-check-" nil ".elc"))
           (byte-compile-error-on-warn t)
           (byte-compile-dest-file-function (lambda (_) elc)))
      (unwind-protect
          (unless (byte-compile-file file)
            (setq failed t))
        (when (file-exists-p elc)
          (delete-file elc))))
    (let ((checkdoc-diagnostic-buffer "*Warnings*"))
      (when (get-buffer "*Warnings*")
        (kill-buffer "*Warnings*"))
      (checkdoc-file file)
      (when-let* ((buf (get-buffer "*Warnings*")))
        (with-current-buffer buf
          (let ((text (string-trim (buffer-string))))
            (unless (string-empty-p text)
              (princ (format "%s\n" text) #'external-debugging-output)
              (setq failed t)))))))
  (when failed
    (kill-emacs 1)))

(provide 'check-elisp)
;;; check-elisp.el ends here
