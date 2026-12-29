;;; nnus-tests.el --- ERT smoke tests for nnus -*- lexical-binding: t; -*-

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

;; Minimal ERT test suite for the nnus entrypoint.

;;; Code:

(require 'ert)
(require 'nnus)

(ert-deftest nnus-version-defined-p ()
  "Ensure variable `nnus-version' and prerelease SemVer parse."
  (should (stringp nnus-version))
  (should (listp (version-to-list nnus-version)))
  (should (equal (version-to-list "1.0.0-rc1") '(1 0 0 -1 1)))
  (should (version< "1.0.0-rc1" "1.0.0")))

(ert-deftest nnus-user-agent-registered-p ()
  "Ensure `nnus-user-agent' is registered."
  (should
   (eq (get 'nnus-user-agent 'composefunc) #'nnus-compose-mail)))

(provide 'nnus-tests)
;;; nnus-tests.el ends here
