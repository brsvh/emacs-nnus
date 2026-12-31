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
    (should (equal (nnus-render-glyph 'unread uni) "•"))
    (should (equal (nnus-render-glyph 'ticked uni) "★"))
    (should (equal (nnus-render-glyph 'dormant uni) "☾"))
    (should (equal (nnus-render-glyph 'read uni) "◦"))
    (should (equal (nnus-render-glyph 'persistent uni) "▣"))
    (should (equal (nnus-render-glyph 'encrypted uni) "◈"))
    (should (equal (nnus-render-glyph 'sync-pending uni) "⟳"))
    (should (equal (nnus-render-glyph 'undownloaded uni) "·"))
    (should (equal (nnus-render-glyph 'sparse uni) "⋯"))
    (should (equal (nnus-render-glyph 'unread asc) "*"))
    (should (equal (nnus-render-glyph 'ticked asc) "!"))
    (should (equal (nnus-render-glyph 'dormant asc) "?"))
    (should (equal (nnus-render-glyph 'sync-pending asc) "~"))
    (should (equal (nnus-render-glyph 'sparse asc) "Q"))
    (should (equal (nnus-render-glyph 'attachment asc) "@"))
    ;; Group, Topic, and RFC 6154 Special-Use tri-mode glyphs.
    (should (equal (nnus-render-glyph 'proto-nntp uni) "§"))
    (should (equal (nnus-render-glyph 'proto-imap uni) "✉"))
    (should (equal (nnus-render-glyph 'proto-maildir uni) "▤"))
    (should (equal (nnus-render-glyph 'proto-feed uni) "◉"))
    (should (equal (nnus-render-glyph 'proto-search uni) "⌕"))
    (should (equal (nnus-render-glyph 'proto-queue uni) "◷"))
    (should (equal (nnus-render-glyph 'proto-drafts uni) "✎"))
    (should (equal (nnus-render-glyph 'proto-archive uni) "▣"))
    (should (equal (nnus-render-glyph 'proto-nndoc uni) "☰"))
    (should (equal (nnus-render-glyph 'role-inbox uni) "⇩"))
    (should (equal (nnus-render-glyph 'role-sent uni) "→"))
    (should (equal (nnus-render-glyph 'role-trash uni) "×"))
    (should (equal (nnus-render-glyph 'role-junk uni) "⚠"))
    (should (equal (nnus-render-glyph 'imap-idle uni) "↯"))
    (should (equal (nnus-render-glyph 'auth-needed uni) "◈"))
    (should (equal (nnus-render-glyph 'group-error uni) "✕"))
    (should (equal (nnus-render-glyph 'groups-total uni) "≈"))
    (should (equal (nnus-render-glyph 'proto-imap asc) "I"))
    (should (equal (nnus-render-glyph 'proto-maildir asc) "M"))
    (should (equal (nnus-render-glyph 'role-inbox asc) "I"))
    (should (equal (nnus-render-glyph 'imap-idle asc) "~"))
    (should (equal (nnus-render-glyph 'groups-total asc) "#"))
    ;; Article, HTML, privacy, and security tri-mode glyphs.
    (should (equal (nnus-render-glyph 'html-webkit uni) "◈"))
    (should (equal (nnus-render-glyph 'html-text uni) "≡"))
    (should (equal (nnus-render-glyph 'html-source uni) "<>"))
    (should (equal (nnus-render-glyph 'external-link uni) "↗"))
    (should (equal (nnus-render-glyph 'image-blocked uni) "⊘"))
    (should (equal (nnus-render-glyph 'privacy-shield uni) "⛨"))
    (should (equal (nnus-render-glyph 'light-paper uni) "☀"))
    (should (equal (nnus-render-glyph 'dark-theme uni) "☾"))
    (should (equal (nnus-render-glyph 'enclosure uni) "♪"))
    (should (equal (nnus-render-glyph 'feed-link uni) "↗"))
    (should (equal (nnus-render-glyph 'warn-icon uni) "⚠"))
    (should (equal (nnus-render-glyph 'cloud-download uni) "⇣"))
    (should (equal (nnus-render-glyph 'certificate uni) "✓"))
    (should (equal (nnus-render-glyph 'code-tags uni) "‹›"))
    (should (equal (nnus-render-glyph 'html-webkit asc) "W"))
    (should (equal (nnus-render-glyph 'image-blocked asc) "!"))
    (should (equal (nnus-render-glyph 'cloud-download asc) "v"))
    (should (equal (nnus-render-glyph 'certificate asc) "S")))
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
  ;; Soft `nerd-icons' integration caches resolved glyphs and family.
  (nnus-render-clear-caches)
  (let ((calls 0)
        (seen-names nil)
        (nnus-ui-glyph-style 'nerd-icons))
    (cl-letf (((symbol-function 'display-graphic-p) (lambda (&optional _) t))
              ((symbol-function 'require)
               (lambda (_feat &optional _file _noerror) t))
              ((symbol-function 'nerd-icons-mdicon)
               (lambda (name &rest _)
                 (setq calls (1+ calls))
                 (push name seen-names)
                 (propertize
                  (if (equal name "nf-md-star")
                      "NSTAR"
                    "NG")
                  'face '(:family "Material Design Icons")))))
      (should (eq (nnus-render-effective-glyph-style) 'nerd-icons))
      (let ((tbl1 (nnus-render-glyph-table 'nerd-icons)))
        (should (> calls 0))
        (should (member "nf-md-file_compare" seen-names))
        (should (member "nf-md-exclamation_thick" seen-names))
        (should (member "nf-md-web" seen-names))
        (should (member "nf-md-image_off_outline" seen-names))
        (should (member "nf-md-cloud_download_outline" seen-names))
        (should-not (member "nf-md-file_diff" seen-names))
        (let ((first-calls calls)
              (tbl2 (nnus-render-glyph-table 'nerd-icons)))
          (should (eq tbl1 tbl2))
          (should (= calls first-calls))
          (should (equal (nnus-render-glyph 'ticked tbl1) "NSTAR"))
          ;; Slot cell and MIME badges must preserve nerd-icons `:family'.
          (let* ((cell (nnus-render-slot-cell
                        'ticked 'nnus-summary-ticked 'nerd-icons))
                 (fprop (get-text-property 0 'face cell))
                 (mentry (nnus-render-mime-badge-entry
                          nnus-mime-class-patch 'nerd-icons))
                 (mface (nth 2 (car (cdr mentry)))))
            (should (equal fprop
                           '(nnus-summary-ticked
                             (:family "Material Design Icons"))))
            (should (equal mface
                           '(nnus-summary-badge-patch
                             (:family "Material Design Icons")))))))))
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
  ;; Thread guides: ancestor step width matches branch + space width.
  (should (equal (nnus-render-format-guide "│ ├─" 'unicode nil)
                 "│  ├─"))
  (should (equal (nnus-render-format-guide "  └─" 'unicode nil)
                 "   └─"))
  (should (equal (nnus-render-format-guide "│ ├─" 'ascii nil)
                 "|  +-"))
  (should (equal (nnus-render-format-guide "  └─" 'ascii nil)
                 "   `-"))
  (should (equal (nnus-render-format-guide "│ ├─" 'compact nil)
                 "│ ├"))
  (should (equal (nnus-render-format-guide "  └─" 'compact nil)
                 "  └"))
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
  "Verify header-line builders stay fast and never call pixel width."
  (let ((px-calls 0)
        (spec (list :action-label "Update:"
                    :action-value "12:00"
                    :info-label "Group:"
                    :info-value "gmane.emacs.devel"
                    :unread 12
                    :shown 400
                    :style 'ascii
                    :extras '((10 "limit:2" nnus-header-line-extra)
                              (20 "sort:date" nnus-ui-muted)))))
    (cl-letf (((symbol-function 'string-pixel-width)
               (lambda (&rest _)
                 (setq px-calls (1+ px-calls))
                 0)))
      (let ((t0 (float-time)))
        (dotimes (_ 100)
          (nnus-render-header-line
           "[Summary]" "gmane.emacs.devel" "local-inn · +3 new"
           "42/1200 unread · 15/1200" 80))
        (let ((avg-ms (/ (* 1000.0 (- (float-time) t0)) 100.0)))
          (should (< avg-ms 0.5))))
      ;; Two-zone header-line: priority pruning, memoization, speed.
      (let ((h1 (nnus-render-header-line-zones spec 100))
            (h2 (nnus-render-header-line-zones spec 100))
            (h-tight (nnus-render-header-line-zones spec 44))
            (h-side (nnus-render-header-line-zones
                     (list :action-label "Update:"
                           :action-value "2m ago"
                           :info-label "Topics:"
                           :info-value "subscribed"
                           :unread 1234
                           :shown 18
                           :total-icon 'groups-total
                           :sidebar-threshold 48
                           :sidebar-label "Topics"
                           :style 'ascii)
                     32)))
        (should (eq h1 h2))
        (should (string-match-p "limit:2" h1))
        (should (string-match-p "12" h-tight))
        (should-not (string-match-p "sort:date" h-tight))
        (should (string-match-p "Topics" h-side))
        (should (string-match-p "1\\.2k" h-side))
        (should-not (string-match-p "2m ago" h-side))
        ;; Standalone vs split extra filtering and space+dot subjects.
        (let* ((aspec
                (list :action-label ""
                      :action-value "Article"
                      :action-face 'nnus-header-line-action
                      :info-label "Subject:"
                      :info-value "Re: Emacs 30.1.2 release notes"
                      :extras
                      '((4 "W:sig" nnus-header-line-extra)
                        (10 "g.e.devel | 4u" nnus-ui-muted
                            :standalone-only t)
                        (10 "split-tag" nnus-ui-muted :split-only t))
                      :stats-wide "12:00 | All"
                      :stats-narrow "12:00"
                      :style 'ascii))
               (h-split (nnus-render-header-line-zones
                         (append aspec '(:standalone-p nil)) 110))
               (h-alone (nnus-render-header-line-zones
                         (append aspec '(:standalone-p t)) 110)))
          (should (string-match-p "Emacs 30\\.1\\.2" h-split))
          (should (string-match-p "split-tag" h-split))
          (should-not (string-match-p "g\\.e\\.devel" h-split))
          (should (string-match-p "g\\.e\\.devel" h-alone))
          (should-not (string-match-p "split-tag" h-alone))
          (should (string-match-p "12:00 | All" h-alone))))
      (should (= px-calls 0)))))

(ert-deftest nnus-render-helpers-wrap-and-surface-tint-p ()
  "Verify pure Summary helpers, calendar-year smart date, and tint."
  ;; Group abbreviation, middle truncation, compact count, labels, bytes.
  (should (equal (nnus-render-abbreviate-group "gmane.emacs.devel" 10)
                 "g.e.devel"))
  (should (equal (nnus-render-truncate-middle "abcdefghijkl" 8 nil)
                 "abcd…jkl"))
  (should (equal (nnus-render-truncate-middle "abcdefghijkl" 8 t)
                 "abcd~jkl"))
  (should (equal (nnus-render-compact-count 999) "999"))
  (should (equal (nnus-render-compact-count 1234) "1.2k"))
  (should (equal (nnus-render-compact-count 1234567) "1.2M"))
  (should (equal (nnus-render-format-labels '("work" "vip") 20 nil)
                 "work,vip"))
  (should (equal (nnus-render-format-labels
                  '("alpha" "beta" "gamma") 10 nil)
                 "alpha +2"))
  (should (equal (nnus-render-format-bytes 512) "512B"))
  (should (equal (nnus-render-format-bytes 12700) "12K"))
  (should (equal (nnus-render-format-bytes 3355443) "3.2M"))
  ;; Calendar-year boundary for smart dates (Jan 5 vs Dec 20 prev year).
  (let* ((jan5 (float-time (encode-time 0 0 12 5 1 2026)))
         (dec20 (float-time (encode-time 0 0 12 20 12 2025)))
         (jan2 (float-time (encode-time 0 0 12 2 1 2026))))
    (should (equal (nnus-render-format-date dec20 'smart nil jan5)
                   "2025-12-20"))
    (should (string-match-p "\\`Jan"
                            (nnus-render-format-date
                             jan2 'smart nil jan5))))
  ;; Prose wrapping helper in `nnus-render'.
  (let ((wrapped (nnus-render-wrap-text
                  "alpha beta gamma delta epsilon" 12)))
    (should (string-match-p "\n" wrapped)))
  ;; New Summary and Group semantic faces and killed strike-through.
  (should (eq (face-attribute 'nnus-summary-killed :strike-through) t))
  (should (eq (face-attribute 'nnus-group-killed :strike-through) t))
  (dolist (f '(nnus-header-line-action-label
               nnus-header-line-action-value
               nnus-header-line-info-label
               nnus-header-line-info-value
               nnus-header-line-unread
               nnus-group-current nnus-group-active
               nnus-group-active-bar nnus-topic-heading
               nnus-topic-sub nnus-group-mail-1
               nnus-group-mail-1-empty nnus-group-mail-low
               nnus-group-mail-low-empty nnus-group-news-high
               nnus-group-news-low nnus-group-server
               nnus-group-meta nnus-group-error
               nnus-summary-current nnus-summary-active
               nnus-summary-active-bar nnus-summary-undated
               nnus-summary-thread-unread nnus-summary-thread-read
               nnus-summary-thread-count-unread
               nnus-summary-thread-count
               nnus-summary-author-unread nnus-summary-author-read
               nnus-summary-author-ticked
               nnus-summary-date-unread nnus-summary-date-read
               nnus-summary-label nnus-summary-origin
               nnus-summary-expirable nnus-summary-high-unread
               nnus-summary-low-unread nnus-summary-badge-error
               nnus-ui-banner-warning nnus-ui-banner-error
               nnus-article-header-crosspost nnus-article-header-routing
               nnus-article-header-date nnus-article-cite-attribution
               nnus-article-code-block nnus-article-html-bar
               nnus-ui-banner-info nnus-ui-banner-positive
               nnus-article-mid-button))
    (should (facep f)))
  ;; Surface tint faces never inherit `default', so focus overlays
  ;; preserve underlying foreground, weight, slant, and Nerd Font.
  (dolist (f '(nnus-surface-card nnus-summary-active
                                 nnus-summary-undated
                                 nnus-group-active
                                 nnus-topic-heading
                                 nnus-article-header-card
                                 nnus-article-code-block))
    (should (eq (face-attribute f :inherit) 'unspecified))
    (should (eq (face-attribute f :foreground) 'unspecified))
    (should (eq (face-attribute f :family) 'unspecified))
    (should (eq (face-attribute f :weight) 'unspecified))
    (should (eq (face-attribute f :slant) 'unspecified)))
  ;; TTY disables surface tinting completely.
  (cl-letf (((symbol-function 'display-graphic-p) (lambda (&optional _) nil)))
    (nnus-render-refresh-surface-tint)
    (should (eq (face-attribute 'nnus-summary-current :background)
                'unspecified))
    (should (eq (face-attribute 'nnus-group-current :background)
                'unspecified))
    (should (eq (face-attribute 'nnus-article-header-card :background)
                'unspecified))
    (should (eq (face-attribute 'nnus-article-code-block :background)
                'unspecified)))
  ;; Graphic mode sets only `:background' (even when tinting is off).
  (let ((nnus-ui-surface-tint nil))
    (cl-letf (((symbol-function 'display-graphic-p) (lambda (&optional _) t))
              ((symbol-function 'face-background)
               (lambda (face &rest _)
                 (if (eq face 'highlight) "#d0d0d0" "#ffffff"))))
      (nnus-render-refresh-surface-tint)
      (dolist (f '(nnus-summary-current nnus-group-current))
        (should (equal (face-attribute f :background) "#d0d0d0"))
        (should (eq (face-attribute f :foreground) 'unspecified))
        (should (eq (face-attribute f :family) 'unspecified)))))
  (nnus-render-refresh-surface-tint))

(provide 'nnus-render-tests)
;;; nnus-render-tests.el ends here
