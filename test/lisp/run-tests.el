;;; run-tests.el --- Batch ERT test runner for nnus -*- lexical-binding: t; -*-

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

;; Batch ERT entrypoint for nnus.  Loads every `*-tests.el' file in
;; `test/lisp/' and runs tests matching `NNUS_TEST_SELECTOR' (or all
;; tests when unset).

;;; Code:

(require 'ert)
(require 'seq)
(require 'subr-x)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(set-language-environment "UTF-8")

(let* ((self (file-truename (or load-file-name buffer-file-name)))
       (test-dir (file-name-directory self))
       (files (seq-remove
               (lambda (file)
                 (equal (file-truename file) self))
               (sort (directory-files test-dir t "-tests\\.el\\'")
                     #'string<)))
       (selector-env (getenv "NNUS_TEST_SELECTOR"))
       (selector (if (and selector-env
                          (not (string-empty-p selector-env)))
                     selector-env
                   t)))
  (add-to-list 'load-path test-dir)
  (dolist (file files)
    (load file nil 'nomessage))
  (ert-run-tests-batch-and-exit selector))

(provide 'run-tests)
;;; run-tests.el ends here
