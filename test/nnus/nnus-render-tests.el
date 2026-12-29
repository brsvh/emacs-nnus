;;; nnus-render-tests.el --- ERT tests for nnus-render -*- lexical-binding: t; -*-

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

;; Offline unit tests for `nnus-render' and semantic face upgrades:
;; tri-mode glyph caching (including optional `nerd-icons' soft
;; integration and missing-package fallback), 16-state `mime_class'
;; badge lookup, four-zone sticky header-lines across 72/80/120
;; columns, smart/relative/ISO dates, author/guide formatters,
;; declarative column solver, and face distinctness.

;;; Code:

(require 'ert)
(require 'nnus-faces)
(require 'nnus-render)
(require 'nnus-util)

(ert-deftest nnus-render-tri-mode-glyph-cache-and-fallback-p ()
  "Verify built-in unicode/ascii caches and nerd-icons fallback."
  (nnus-render-clear-caches)
  (let ((uni (nnus-render-glyph-table 'unicode))
        (asc (nnus-render-glyph-table 'ascii)))
    (should (eq uni (nnus-render-glyph-table 'unicode)))
    (should (equal (nnus-render-glyph 'unread uni) "●"))
    (should (equal (nnus-render-glyph 'ticked uni) "★"))
    (should (equal (nnus-render-glyph 'unread asc) "*"))
    (should (equal (nnus-render-glyph 'ticked asc) "!"))
    (should (equal (nnus-render-glyph 'attachment asc) "@")))
  ;; When `nerd-icons' is absent on a graphic frame, degrade cleanly
  ;; to `unicode'; on TTY degrade to `ascii'.
  (let ((nnus-ui-glyph-style 'nerd-icons))
    (cl-letf (((symbol-function 'display-graphic-p) (lambda (&optional _) t))
              ((symbol-function 'require)
               (lambda (feat &optional _file noerror)
                 (if (eq feat 'nerd-icons)
                     (if noerror nil (error "Missing"))
                   t))))
      (should (eq (nnus-render-effective-glyph-style) 'unicode)))
    (cl-letf (((symbol-function 'display-graphic-p) (lambda (&optional _) nil)))
      (should (eq (nnus-render-effective-glyph-style) 'ascii))))
  ;; Soft `nerd-icons' integration caches resolved glyphs once.
  (nnus-render-clear-caches)
  (let ((calls 0)
        (nnus-ui-glyph-style 'nerd-icons))
    (cl-letf (((symbol-function 'display-graphic-p) (lambda (&optional _) t))
              ((symbol-function 'require)
               (lambda (_feat &optional _file _noerror) t))
              ((symbol-function 'nerd-icons-mdicon)
               (lambda (name &rest _)
                 (setq calls (1+ calls))
                 (if (equal name "nf-md-star") "NSTAR" "NG"))))
      (should (eq (nnus-render-effective-glyph-style) 'nerd-icons))
      (let ((tbl1 (nnus-render-glyph-table 'nerd-icons)))
        (should (> calls 0))
        (let ((first-calls calls)
              (tbl2 (nnus-render-glyph-table 'nerd-icons)))
          (should (eq tbl1 tbl2))
          (should (= calls first-calls))
          (should (equal (nnus-render-glyph 'ticked tbl1) "NSTAR"))))))
  (nnus-render-clear-caches))

(ert-deftest nnus-render-mime-class-badge-cache-p ()
  "Verify O(1) 16-state `article.mime_class' badge lookup."
  (nnus-render-clear-caches)
  (let ((none (nnus-render-mime-badge-entry 0 'ascii))
        (att-patch (nnus-render-mime-badge-entry
                    (logior nnus-mime-class-attachment
                            nnus-mime-class-patch)
                    'ascii))
        (all4 (nnus-render-mime-badge-entry
               (logior nnus-mime-class-attachment
                       nnus-mime-class-patch
                       nnus-mime-class-signed
                       nnus-mime-class-encrypted)
               'ascii)))
    (should (equal (car none) ""))
    (should (null (cdr none)))
    (should (equal (car att-patch) "@ +"))
    (should (= (length (cdr att-patch)) 2))
    (should (equal (car all4) "@ + S C"))
    (should (= (length (cdr all4)) 4))
    ;; Repeated lookups return the identical cached cons cell.
    (should (eq att-patch
                (nnus-render-mime-badge-entry
                 (logior nnus-mime-class-attachment
                         nnus-mime-class-patch)
                 'ascii)))))

(ert-deftest nnus-render-header-line-widths-p ()
  "Verify four-zone sticky header-line fits 72, 80, and 120 columns."
  (dolist (w '(72 80 120))
    (let ((line (nnus-render-header-line
                 "SUMMARY"
                 "gmane.emacs.devel [local-inn]"
                 "limit:2  syncing..."
                 "120/347379 unread"
                 w)))
      (should (stringp line))
      (should (string-match-p "SUMMARY" line))
      (should (string-match-p "120/347379 unread" line))
      ;; Must carry an `:align-to' display spacer (never pixel-width).
      (let ((found nil))
        (dotimes (i (length line))
          (let ((disp (get-text-property i 'display line)))
            (when (and (consp disp) (eq (car disp) 'space)
                       (eq (cadr disp) :align-to))
              (setq found (caddr disp)))))
        (should (integerp found))
        (should (< found w))))))

(ert-deftest nnus-render-dates-authors-guides-columns-p ()
  "Verify date styles, author extraction, guides, and column solver."
  (let ((now 1767000000))
    ;; ISO date
    (should (equal (nnus-render-format-date 1767000000 'iso nil now)
                   "2025-12-29"))
    ;; Relative dates
    (should (equal (nnus-render-format-date (- now 30) 'relative nil now)
                   "just now"))
    (should (equal (nnus-render-format-date (- now 300) 'relative nil now)
                   "5m ago"))
    (should (equal (nnus-render-format-date (- now 7200) 'relative nil now)
                   "2h ago"))
    (should (equal (nnus-render-format-date (- now (* 3 86400))
                                            'relative nil now)
                   "3d ago"))
    ;; Smart dates (today HH:MM, recent Mon DD, old YYYY-MM-DD)
    (should (string-match-p
             "\\`[0-9][0-9]:[0-9][0-9]\\'"
             (nnus-render-format-date (- now 600) 'smart nil now)))
    (should (equal (nnus-render-format-date (- now (* 400 86400))
                                            'smart nil now)
                   "2024-11-24")))
  ;; Author extraction
  (should (equal (nnus-render-format-author
                  "\"Alice Dev\" <alice@example.org>" 'name-or-address)
                 "Alice Dev"))
  (should (equal (nnus-render-format-author
                  "\"Alice Dev\" <alice@example.org>" 'address-only)
                 "alice@example.org"))
  (should (equal (nnus-render-format-author
                  "bob@example.org" 'name-only)
                 "bob"))
  ;; Thread guides
  (should (equal (nnus-render-format-guide "│ ├─" 'ascii nil)
                 "| +-"))
  (should (equal (nnus-render-format-guide "└─" 'ascii t)
                 "`-[+] "))
  (should (equal (nnus-render-format-guide "├─" 'unicode t)
                 "├─▸ "))
  ;; Declarative column solver at 72, 80, 120 cols
  (dolist (w '(72 80 120))
    (let* ((cols (nnus-render-resolve-columns
                  '((marks 4)
                    (subject :grow t :min 16)
                    (author 18 :min 10)
                    (date 10 :min 8))
                  w))
           (last-c (car (last cols))))
      (should (= (length cols) 4))
      (should (<= (+ (plist-get last-c :col)
                     (plist-get last-c :width))
                  w)))))

(ert-deftest nnus-render-faces-and-validators-p ()
  "Verify differentiated quote faces, semantic primitives, validators."
  (should-not (equal (face-attribute 'nnus-article-quote-1 :inherit)
                     (face-attribute 'nnus-article-quote-2 :inherit)))
  (should-not (equal (face-attribute 'nnus-article-quote-2 :inherit)
                     (face-attribute 'nnus-article-quote-3 :inherit)))
  (dolist (f '(nnus-ui-accent nnus-ui-attention nnus-ui-info
                              nnus-ui-muted nnus-ui-negative nnus-ui-neutral
                              nnus-ui-positive nnus-ui-warning
                              nnus-header-line-action nnus-header-line-info
                              nnus-header-line-extra nnus-header-line-stats
                              nnus-surface-card nnus-surface-separator))
    (should (facep f)))
  (should-error
   (funcall (get 'nnus-ui-glyph-style 'custom-set)
            'nnus-ui-glyph-style 'invalid-style)
   :type 'user-error))

(ert-deftest nnus-render-header-line-latency-budget-p ()
  "Verify 4-zone `nnus-render-header-line' stays well under 0.5 ms/call."
  (let ((t0 (float-time)))
    (dotimes (_ 100)
      (nnus-render-header-line
       "[Summary]" "gmane.emacs.devel" "local-inn · +3 new"
       "42/1200 unread · 15/1200" 80))
    (let ((avg-ms (/ (* 1000.0 (- (float-time) t0)) 100.0)))
      (should (< avg-ms 0.5)))))

(provide 'nnus-render-tests)
;;; nnus-render-tests.el ends here
