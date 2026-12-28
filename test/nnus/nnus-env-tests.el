;;; nnus-env-tests.el --- Environment check tests for nnus -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-env-report' and `nnus-check-env'.

;;; Code:

(require 'ert)
(require 'nnus)

(ert-deftest nnus-env-report-checks-emacs-and-json-p ()
  "Verify Emacs version, `Package-Requires', and JSON detection."
  (let* ((report (nnus-env-report))
         (textui (plist-get report :textui)))
    (should (equal (plist-get report :emacs-required) "30.1"))
    (should (plist-get report :emacs-ok))
    (should (plist-get report :native-json))
    (should (listp textui))
    (should (equal (plist-get textui :required) "0.9.0"))
    (when (plist-get textui :available)
      (should (stringp (plist-get textui :version)))
      (should (plist-get textui :version-ok))
      (should (plist-get textui :ok)))))

(ert-deftest nnus-env-report-handles-missing-ctl-p ()
  "Verify graceful reporting when `nnusctl' is absent."
  (let* ((nnus-ctl-program "nnusctl-nonexistent-binary-for-test")
         (report (nnus-env-report)))
    (should-not (plist-get report :ctl-file))
    (should-not (plist-get report :doctor))
    (should-not (plist-get report :ok))))

(ert-deftest nnus-check-env-returns-report-p ()
  "Verify `nnus-check-env' executes cleanly and returns a plist."
  (let* ((nnus-ctl-program "nnusctl-nonexistent-binary-for-test")
         (report (nnus-check-env)))
    (should (listp report))
    (should (equal (plist-get report :emacs-version) emacs-version))))

(provide 'nnus-env-tests)
;;; nnus-env-tests.el ends here
