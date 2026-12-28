;;; nnus-mime-tests.el --- Standalone MIME helper ERT suite -*- lexical-binding: t; -*-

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

;; Standalone unit tests for `nnus-mime.el': filename sanitization,
;; collision-free path generation, text MIME classification, and
;; saved-mark hook notification.

;;; Code:

(require 'ert)
(require 'nnus-mime)

(ert-deftest nnus-mime-filename-and-text-helpers-p ()
  "Verify MIME filename sanitization, defaults, and text predicates."
  (should (equal (nnus-mime-sanitize-filename "/etc/passwd") "passwd"))
  (should (equal (nnus-mime-sanitize-filename "..") "part.bin"))
  (should (equal (nnus-mime-sanitize-filename "a b/c:d.pdf") "c_d.pdf"))
  (should (equal (nnus-mime-default-part-filename
                  42 '(:id 3 :mime "text/x-patch"))
                 "article-42-part-3.patch"))
  (should (equal (nnus-mime-default-part-filename
                  42 '(:id 2 :name "report.pdf" :mime "application/pdf"))
                 "report.pdf"))
  (should (nnus-mime-text-p "text/plain"))
  (should (nnus-mime-text-p "application/json"))
  (should-not (nnus-mime-text-p "application/pdf")))

(ert-deftest nnus-mime-unique-path-and-saved-hook-p ()
  "Verify non-colliding paths and `nnus-mime-saved-functions' dispatch."
  (let ((dir (make-temp-file "nnus-mime-unit-" t)))
    (unwind-protect
        (let ((first (expand-file-name "demo.txt" dir)))
          (write-region "a" nil first nil 'quiet)
          (should (equal (nnus-mime-unique-path dir "demo.txt")
                         (expand-file-name "demo-2.txt" dir)))
          (let ((seen nil)
                (nnus-mime-saved-functions nil))
            (add-hook 'nnus-mime-saved-functions
                      (lambda (buf aid res)
                        (push (list buf aid (plist-get res :saved_marked))
                              seen)))
            (with-temp-buffer
              (nnus-mime-notify-saved
               (current-buffer) 77 '(:saved_marked t))
              (should (equal seen (list (list (current-buffer) 77 t)))))))
      (delete-directory dir t))))

(provide 'nnus-mime-tests)
;;; nnus-mime-tests.el ends here
