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
(require 'nnus-article)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-window)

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

(ert-deftest nnus-custom-option-validators-p ()
  "Verify `:set' validators reject invalid option values."
  (let ((specs
         '((nnus-group-default-level 1 9 (0 10 "5"))
           (nnus-group-default-sort unread score ("alphabet" bogus))
           (nnus-group-layout two-line single-line (bogus "two-line"))
           (nnus-group-entry-padding 0 2.0 (-0.1 2.5 "0.2"))
           (nnus-group-topic-padding 0 2.0 (-0.1 2.5 "0.35"))
           (nnus-group-sidebar-width-threshold 20 80 (19 81 "48"))
           (nnus-ipc-timeout 0.5 120.0 (0 -1 "60"))
           (nnus-ipc-remote-wait-policy wait-empty wait-explicit
                                        (bogus "non-blocking"))
           (nnus-window-group-width 10 40 (9 0))
           (nnus-window-refresh-delay 0 0.25 (-0.1))
           (nnus-browse-page-size 1 250 (0 -5))
           (nnus-server-bogus-cache-seconds 0 600 (-1))
           (nnus-server-bogus-confirm-policy report auto-kill (bogus))
           (nnus-browse-foreign-retention session persistent (bogus))
           (nnus-article-max-inline-bytes 1024 65536 (512 -1))
           (nnus-article-max-diff-fontify-lines 0 100 (-1))
           (nnus-article-image-max-rows 1 30 (0 -2))
           (nnus-summary-large-group-threshold nil 0 (-1 t))
           (nnus-summary-large-ephemeral-threshold nil 50 (-5 t))
           (nnus-summary-default-mode flat threaded (bogus))
           (nnus-summary-flat-style single-line two-line (bogus "flat"))
           (nnus-summary-slot-align fixed compact (bogus t))
           (nnus-summary-entry-padding 0 2.0 (-0.1 2.5 "0.2"))
           (nnus-summary-thread-inner-padding 0.5 0 (-0.1 2.5 "0"))
           (nnus-summary-user-addresses "me@ex" ("a@ex" "b@ex")
                                        (123 (123)))
           (nnus-summary-default-sort date artnum ("date" bogus))
           (nnus-summary-goto-unread never nil (always))
           (nnus-summary-end-of-article-action next-article stop
                                               (bogus t))
           (nnus-summary-refer-thread-limit t 1 (0 -3)))))
    (dolist (spec specs)
      (let* ((sym (nth 0 spec))
             (good1 (nth 1 spec))
             (good2 (nth 2 spec))
             (bads (nth 3 spec))
             (orig (default-value sym)))
        (unwind-protect
            (progn
              (customize-set-variable sym good1)
              (should (equal (default-value sym) good1))
              (customize-set-variable sym good2)
              (should (equal (default-value sym) good2))
              (dolist (bad bads)
                (should-error (customize-set-variable sym bad)
                              :type 'user-error)
                (should (equal (default-value sym) good2))))
          (customize-set-variable sym orig))))))

(ert-deftest nnus-elisp-policy-combinatorial-matrix-p ()
  "Verify end-of-article action, goto-unread, and group sort combos."
  ;; 1. Group default sort converts symbol to wire string cleanly.
  (dolist (sym '(alphabet real-name unread level method rank score))
    (let ((nnus-group-default-sort sym)
          (sent-by nil))
      (cl-letf (((symbol-function 'nnus-ipc-call)
                 (lambda (method &optional params &rest _)
                   (when (equal method "group.sort")
                     (setq sent-by (plist-get params :by)))
                   (cons (list :rows []) "")))
                ((symbol-function 'nnus-group-apply-order)
                 (lambda (&rest _) nil)))
        (nnus-group-sort-groups)
        (should (equal sent-by (symbol-name sym))))))
  ;; 2. Combinatorial matrix: 3 end-of-article actions x 3 goto-unread
  ;;    modes x circular/stop flags.
  (dolist (action '(next-unread next-article stop))
    (dolist (goto '(t never nil))
      (let ((nnus-summary-end-of-article-action action)
            (nnus-summary-goto-unread goto)
            (picked nil))
        (cl-letf (((symbol-function 'nnus-summary-aid-at-point)
                   (lambda () 42))
                  ((symbol-function
                    'nnus-summary--article-showing-current-p)
                   (lambda () t))
                  ((symbol-function 'nnus-summary--article-window)
                   (lambda (&rest _) (selected-window)))
                  ((symbol-function 'pos-visible-in-window-p)
                   (lambda (&rest _) t))
                  ((symbol-function 'nnus-summary-next-unread-article)
                   (lambda (&rest _) (setq picked 'next-unread)))
                  ((symbol-function 'nnus-summary-next-article)
                   (lambda (&rest _) (setq picked 'next-article)))
                  ((symbol-function 'nnus-summary-beginning-of-article)
                   (lambda (&rest _) (setq picked 'circular))))
          (nnus-summary-next-page)
          (pcase action
            ('stop (should (null picked)))
            ('next-article (should (eq picked 'next-article)))
            ('next-unread
             (should (eq picked (if (eq goto 'never)
                                    'next-article
                                  'next-unread)))))
          ;; Explicit circular flag wraps regardless of action.
          (setq picked nil)
          (nnus-summary-next-page nil t nil)
          (should (eq picked 'circular))
          ;; Explicit stop flag halts regardless of circular/action.
          (setq picked nil)
          (nnus-summary-next-page nil t t)
          (should (null picked)))))))

(provide 'nnus-tests)
;;; nnus-tests.el ends here
