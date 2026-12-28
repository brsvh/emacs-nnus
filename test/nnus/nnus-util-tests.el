;;; nnus-util-tests.el --- Shared utility and Customize tree ERT suite -*- lexical-binding: t; -*-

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

;; Unit tests for `nnus-util.el': hierarchical Customize groups,
;; disjoint wire flag bitmasks, and shared defaults.

;;; Code:

(require 'ert)
(require 'nnus-util)

(ert-deftest nnus-util-customize-group-hierarchy-p ()
  "Verify all ten `nnus' customization subgroups are registered."
  (dolist (grp '(nnus nnus-ipc nnus-window nnus-faces nnus-group
                      nnus-server nnus-summary nnus-article
                      nnus-mime nnus-agent nnus-search))
    (should (get grp 'group-documentation))))

(ert-deftest nnus-util-wire-flag-masks-disjoint-p ()
  "Verify article mark and thread flag bitmasks are distinct."
  (let ((mflags (list nnus-mflag-unread nnus-mflag-ticked
                      nnus-mflag-dormant nnus-mflag-sparse
                      nnus-mflag-persistent nnus-mflag-expirable
                      nnus-mflag-replied nnus-mflag-forwarded
                      nnus-mflag-saved nnus-mflag-unseen
                      nnus-mflag-processable nnus-mflag-killed
                      nnus-mflag-downloadable nnus-mflag-fetched))
        (tflags (list nnus-tflag-last-child
                      nnus-tflag-has-children
                      nnus-tflag-collapsed)))
    (should (= (length mflags) (length (delete-dups (copy-sequence mflags)))))
    (should (= (apply #'logior mflags) (1- (ash 1 14))))
    (should (= (length tflags) (length (delete-dups (copy-sequence tflags)))))
    (should (= (apply #'logior tflags) (logior (ash 1 8) (ash 1 9) (ash 1 10))))
    (should (eq nnus-plugged t))))

(provide 'nnus-util-tests)
;;; nnus-util-tests.el ends here
