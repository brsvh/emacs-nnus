;;; nnus-render.el --- Shared modern UI rendering primitives for nnus -*- lexical-binding: t; -*-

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

;; Shared modern UI rendering primitives for all seven nnus views:
;;
;; - Sticky four-zone `header-line-format' layout (Action, Info,
;;   Extra, and right-aligned Stats) sized cleanly for 72/80/120+
;;   column windows without calling `string-pixel-width'.
;; - Pre-cached tri-mode glyph tables (`unicode' on GUI, `ascii' on
;;   TTY, and optional soft `nerd-icons' integration with automatic
;;   fallback to `unicode' when `nerd-icons' is not installed).
;; - O(1) pre-cached 16-state `article.mime_class' badge lookup,
;;   pre-cached `(space :align-to COL)' spacers, smart relative
;;   dates, author extractors, thread-guide styling, declarative
;;   column layout resolution, and theme-derived subtle GUI surface
;;   tinting via Emacs built-in `color-blend'.
;;
;; All hot-path helpers strictly avoid `string-pixel-width' and
;; dynamic icon generation so 70-row Summary scrolling remains well
;; under the 16 ms frame budget.

;;; Code:

(require 'cl-lib)
(require 'color)
(require 'nnus-faces)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

(declare-function nerd-icons-mdicon "nerd-icons"
                  (icon-name &rest args))
(declare-function nerd-icons-codicon "nerd-icons"
                  (icon-name &rest args))
(declare-function nerd-icons-octicon "nerd-icons"
                  (icon-name &rest args))

;;;; Customization Options

(defcustom nnus-ui-glyph-style 'auto
  "Glyph preset used for status marks, badges, and tree indicators.
`auto' selects `unicode' on graphic frames and `ascii' on text
terminals.  `unicode' and `ascii' have zero external dependencies.
`nerd-icons' enables optional soft integration when the external
`nerd-icons' package is installed, falling back to `unicode' when
absent.  All glyph strings are pre-cached once per style."
  :type '(choice (const :tag "Auto (Unicode on GUI, ASCII on TTY)"
                        auto)
                 (const :tag "Unicode (built-in)" unicode)
                 (const :tag "ASCII (built-in)" ascii)
                 (const :tag "Nerd Icons (optional soft integration)"
                        nerd-icons))
  :set (lambda (sym val)
         (nnus-util-set-choice
          sym val '(auto unicode ascii nerd-icons))
         (when (fboundp 'nnus-render-clear-caches)
           (nnus-render-clear-caches)))
  :group 'nnus-ui)

(defcustom nnus-ui-use-header-line t
  "When non-nil, display a sticky four-zone `header-line-format'.
Removes the duplicated in-buffer title line across all seven nnus
views.  Set to nil to keep the classic in-buffer first-line header."
  :type 'boolean
  :group 'nnus-ui)

(defcustom nnus-ui-surface-tint t
  "When non-nil, derive a subtle GUI surface tint from the theme.
On graphic frames, blends `default' background with a small amount
of `default' foreground using built-in `color-blend' to style
`nnus-surface-card' and `nnus-article-attachment-pill' without
hardcoded RGB values.  Disabled automatically on TTY frames."
  :type 'boolean
  :set (lambda (sym val)
         (set-default sym (not (null val)))
         (when (fboundp 'nnus-render-refresh-surface-tint)
           (nnus-render-refresh-surface-tint)))
  :group 'nnus-ui)

;;;; Pre-Cached Spacer and Glyph Tables

(defvar nnus-render--spacer-cache (make-hash-table :test 'eql)
  "Cache mapping display column integers to `align-to' spacers.")

(defvar nnus-render--glyph-unicode
  '((unread . "●")
    (read . " ")
    (ticked . "★")
    (dormant . "◇")
    (sparse . "◌")
    (expirable . "◷")
    (killed . "×")
    (replied . "↶")
    (forwarded . "↷")
    (saved . "↓")
    (unseen . "·")
    (process . "▪")
    (persistent . "▣")
    (downloadable . "⇣")
    (attachment . "📎")
    (patch . "±")
    (signed . "✓")
    (encrypted . "🔒")
    (topic-open . "▾")
    (topic-closed . "▸")
    (thread-folded . "▸")
    (server-open . "●")
    (server-closed . "○")
    (server-offline . "◌")
    (server-denied . "✕")
    (server-error . "!")
    (server-opening . "◐")
    (proto-nntp . "N")
    (proto-mail . "M")
    (proto-feed . "F")
    (proto-search . "S")
    (proto-local . "L")
    (sep-h . "─")
    (quote-bar . "│"))
  "Built-in zero-dependency Unicode glyph alist.")

(defvar nnus-render--glyph-ascii
  '((unread . "*")
    (read . " ")
    (ticked . "!")
    (dormant . "?")
    (sparse . "?")
    (expirable . "E")
    (killed . "K")
    (replied . "A")
    (forwarded . "F")
    (saved . "S")
    (unseen . ".")
    (process . "#")
    (persistent . "*")
    (downloadable . "%")
    (attachment . "@")
    (patch . "+")
    (signed . "S")
    (encrypted . "C")
    (topic-open . "v")
    (topic-closed . ">")
    (thread-folded . "+")
    (server-open . "*")
    (server-closed . "-")
    (server-offline . "o")
    (server-denied . "x")
    (server-error . "!")
    (server-opening . "~")
    (proto-nntp . "N")
    (proto-mail . "M")
    (proto-feed . "F")
    (proto-search . "S")
    (proto-local . "L")
    (sep-h . "-")
    (quote-bar . "|"))
  "Built-in zero-dependency ASCII glyph alist.")

(defvar nnus-render--nerd-specs
  '((unread md "nf-md-circle_medium")
    (ticked md "nf-md-star")
    (dormant md "nf-md-diamond_outline")
    (sparse md "nf-md-circle_outline")
    (expirable md "nf-md-clock_outline")
    (killed md "nf-md-close")
    (replied md "nf-md-reply")
    (forwarded md "nf-md-share")
    (saved md "nf-md-content_save_outline")
    (process md "nf-md-checkbox_marked")
    (persistent md "nf-md-pin")
    (downloadable md "nf-md-download")
    (attachment md "nf-md-paperclip")
    (patch md "nf-md-file_diff")
    (signed md "nf-md-shield_check_outline")
    (encrypted md "nf-md-lock_outline")
    (topic-open md "nf-md-chevron_down")
    (topic-closed md "nf-md-chevron_right")
    (thread-folded md "nf-md-chevron_right")
    (server-open md "nf-md-check_circle_outline")
    (server-closed md "nf-md-circle_outline")
    (server-offline md "nf-md-cloud_off_outline")
    (server-denied md "nf-md-cancel")
    (server-error md "nf-md-alert_circle_outline")
    (server-opening md "nf-md-sync")
    (proto-nntp md "nf-md-newspaper_variant_outline")
    (proto-mail md "nf-md-email_outline")
    (proto-feed md "nf-md-rss")
    (proto-search md "nf-md-magnify")
    (proto-local md "nf-md-archive_outline"))
  "Optional `nerd-icons' glyph specifications cached once on demand.")

(defvar nnus-render--glyph-tables (make-hash-table :test 'eq)
  "Pre-cached hash tables keyed by resolved style symbol.")

(defvar nnus-render--mime-badge-cache (make-hash-table :test 'eq)
  "Pre-cached 16-entry `mime_class' badge vectors per glyph style.")

(defvar nnus-render--date-cache (make-hash-table :test 'equal)
  "Pre-cached formatted date strings keyed by `(STYLE DAY FORMAT)'.")

(defvar nnus-render--theme-hook-installed nil
  "Non-nil once `nnus-render-refresh-surface-tint' is on theme hooks.")

(defun nnus-render-clear-caches ()
  "Clear pre-cached glyph, badge, date, and spacer tables."
  (clrhash nnus-render--glyph-tables)
  (clrhash nnus-render--mime-badge-cache)
  (clrhash nnus-render--date-cache)
  (clrhash nnus-render--spacer-cache))

(defun nnus-render-effective-glyph-style (&optional frame)
  "Return the resolved glyph style symbol for FRAME.
Returns one of `unicode', `ascii', or `nerd-icons'."
  (let ((graphic (display-graphic-p frame)))
    (pcase nnus-ui-glyph-style
      ('ascii 'ascii)
      ('unicode 'unicode)
      ('nerd-icons
       (if (and graphic (require 'nerd-icons nil t))
           'nerd-icons
         (if graphic 'unicode 'ascii)))
      (_ (if graphic 'unicode 'ascii)))))

(defun nnus-render--resolve-nerd-glyph (spec)
  "Evaluate a single `nerd-icons' SPEC safely, or return nil."
  (let ((kind (nth 1 spec))
        (name (nth 2 spec)))
    (condition-case nil
        (let ((s (pcase kind
                   ('md (and (fboundp 'nerd-icons-mdicon)
                             (nerd-icons-mdicon name)))
                   ('cod (and (fboundp 'nerd-icons-codicon)
                              (nerd-icons-codicon name)))
                   ('oct (and (fboundp 'nerd-icons-octicon)
                              (nerd-icons-octicon name))))))
          (when (and (stringp s) (not (string-empty-p s)))
            (substring-no-properties s)))
      (error nil))))

(defun nnus-render--build-glyph-table (style)
  "Construct a fast hash table of glyph strings for resolved STYLE."
  (let ((tbl (make-hash-table :test 'eq :size 48))
        (base (if (eq style 'ascii)
                  nnus-render--glyph-ascii
                nnus-render--glyph-unicode)))
    (dolist (pair base)
      (puthash (car pair) (cdr pair) tbl))
    (when (and (eq style 'nerd-icons)
               (require 'nerd-icons nil t))
      (dolist (spec nnus-render--nerd-specs)
        (let ((g (nnus-render--resolve-nerd-glyph spec)))
          (when g
            (puthash (car spec) g tbl)))))
    tbl))

(defun nnus-render-glyph-table (&optional style frame)
  "Return the pre-cached glyph hash table for STYLE on FRAME."
  (let ((eff (or style (nnus-render-effective-glyph-style frame))))
    (or (gethash eff nnus-render--glyph-tables)
        (puthash eff (nnus-render--build-glyph-table eff)
                 nnus-render--glyph-tables))))

(defsubst nnus-render-glyph (key &optional table)
  "Return pre-cached glyph string for KEY from TABLE."
  (or (gethash key (or table (nnus-render-glyph-table))) ""))

(defun nnus-render-align-spacer (col)
  "Return a cached single-space string aligned to display column COL."
  (let ((c (max 0 (truncate col))))
    (or (gethash c nnus-render--spacer-cache)
        (puthash c
                 (propertize " " 'display (list 'space :align-to c))
                 nnus-render--spacer-cache))))

(defun nnus-render-fit-width (text max-width)
  "Truncate TEXT to at most MAX-WIDTH display columns cleanly.
Uses `truncate-string-to-width' and never calls `string-pixel-width'."
  (let* ((clean (if (stringp text) text ""))
         (limit (max 1 max-width)))
    (if (<= (string-width clean) limit)
        clean
      (truncate-string-to-width
       clean limit nil nil (if (> limit 2) "…" nil)))))

;;;; Pre-Cached 16-State `article.mime_class' Badges

(defun nnus-render--build-mime-badge-vec (style)
  "Pre-compute all 16 `(TEXT . SPANS)' badge entries for STYLE.
Index bits: bit 0 attachment, bit 1 patch, bit 2 signed, bit 3
encrypted.  Each span is `(START END FACE)' relative to TEXT."
  (let ((tbl (nnus-render-glyph-table style))
        (vec (make-vector 16 nil)))
    (dotimes (idx 16)
      (let ((parts nil)
            (spans nil)
            (off 0))
        (dolist (spec `((1 attachment nnus-summary-badge-attachment)
                        (2 patch nnus-summary-badge-patch)
                        (4 signed nnus-summary-badge-signed)
                        (8 encrypted nnus-summary-badge-encrypted)))
          (when (/= (logand idx (nth 0 spec)) 0)
            (let ((g (nnus-render-glyph (nth 1 spec) tbl)))
              (when (and (stringp g) (not (string-empty-p g)))
                (when (> off 0)
                  (push " " parts)
                  (setq off (1+ off)))
                (push (list off (+ off (length g)) (nth 2 spec)) spans)
                (push g parts)
                (setq off (+ off (length g)))))))
        (aset vec idx
              (cons (if parts (apply #'concat (nreverse parts)) "")
                    (nreverse spans)))))
    vec))

(defun nnus-render-mime-badge-entry (mime-class &optional style frame)
  "Return pre-cached `(TEXT . SPANS)' for 8-bit MIME-CLASS on FRAME.
STYLE overrides the resolved glyph style when non-nil.  O(1) array
lookup with zero allocation on the Summary scroll hot path."
  (let* ((mc (if (integerp mime-class) mime-class 0))
         (idx (logior
               (if (/= (logand mc nnus-mime-class-attachment) 0) 1 0)
               (if (/= (logand mc nnus-mime-class-patch) 0) 2 0)
               (if (/= (logand mc nnus-mime-class-signed) 0) 4 0)
               (if (/= (logand mc nnus-mime-class-encrypted) 0) 8 0)))
         (eff (or style (nnus-render-effective-glyph-style frame)))
         (vec (or (gethash eff nnus-render--mime-badge-cache)
                  (puthash eff
                           (nnus-render--build-mime-badge-vec eff)
                           nnus-render--mime-badge-cache))))
    (aref vec idx)))

;;;; Sticky Four-Zone `header-line-format'

(defun nnus-render-header-line
    (action info extra stats &optional width)
  "Format a four-zone sticky header-line string within WIDTH columns.
Zones are ACTION (leading view badge), INFO (primary context),
EXTRA (secondary filter/sync status), and STATS (right-aligned
counts).  Truncates EXTRA then INFO on narrow 72/80-column windows
without calling `string-pixel-width'."
  (let* ((w (max 24 (or width (window-body-width) 80)))
         (act-s (if (and (stringp action) (not (string-empty-p action)))
                    (concat " " action)
                  ""))
         (info-raw (if (stringp info) info ""))
         (extra-raw (if (stringp extra) extra ""))
         (stats-s (if (and (stringp stats) (not (string-empty-p stats)))
                      (concat stats " ")
                    ""))
         (act-w (string-width act-s))
         (stats-w (string-width stats-s))
         (avail (max 4 (- w act-w stats-w 3)))
         (info-s "")
         (extra-s ""))
    (unless (string-empty-p info-raw)
      (let* ((gap-a (if (string-empty-p act-s) 0 2))
             (budget (max 4 (- avail gap-a)))
             (extra-need (if (string-empty-p extra-raw)
                             0
                           (+ 2 (min 28 (string-width extra-raw)))))
             (info-budget (if (> budget (+ 12 extra-need))
                              (- budget extra-need)
                            budget)))
        (setq info-s (nnus-render-fit-width info-raw info-budget))))
    (unless (string-empty-p extra-raw)
      (let* ((used (+ (if (string-empty-p act-s) 0 (+ act-w 2))
                      (string-width info-s)))
             (rem (- w stats-w used 4)))
        (when (>= rem 6)
          (setq extra-s (nnus-render-fit-width extra-raw rem)))))
    (let* ((lhs-parts nil))
      (unless (string-empty-p act-s)
        (push (propertize act-s 'face 'nnus-header-line-action)
              lhs-parts))
      (unless (string-empty-p info-s)
        (when lhs-parts (push "  " lhs-parts))
        (push (propertize info-s 'face 'nnus-header-line-info)
              lhs-parts))
      (unless (string-empty-p extra-s)
        (when lhs-parts (push "  " lhs-parts))
        (push (propertize extra-s 'face 'nnus-header-line-extra)
              lhs-parts))
      (let* ((lhs (if lhs-parts
                      (apply #'concat (nreverse lhs-parts))
                    ""))
             (lhs-w (string-width lhs)))
        (if (string-empty-p stats-s)
            lhs
          (let ((col (max (1+ lhs-w) (- w stats-w))))
            (concat lhs
                    (nnus-render-align-spacer col)
                    (propertize stats-s
                                'face 'nnus-header-line-stats))))))))

;;;; Smart Relative Dates, Authors, and Thread Guides

(defun nnus-render-format-date
    (unix-secs style &optional custom-format now-secs)
  "Format UNIX-SECS according to date display STYLE.
STYLE is one of `smart', `relative', `iso', or `custom'.
CUSTOM-FORMAT is used when STYLE is `custom'.  NOW-SECS defaults to
current wall time."
  (if (not (and (integerp unix-secs) (> unix-secs 0)))
      (if (eq style 'iso) "---- -- --" "     -")
    (let* ((now (or now-secs (floor (float-time))))
           (delta (- now unix-secs)))
      (pcase style
        ('iso
         (let* ((day (/ unix-secs 86400))
                (key (list 'iso day nil)))
           (or (gethash key nnus-render--date-cache)
               (puthash key
                        (format-time-string
                         "%Y-%m-%d" (seconds-to-time unix-secs) t)
                        nnus-render--date-cache))))
        ('custom
         (let ((fmt (or custom-format "%Y-%m-%d")))
           (format-time-string fmt (seconds-to-time unix-secs))))
        ('relative
         (cond
          ((< delta 60) "just now")
          ((< delta 3600) (format "%dm ago" (/ delta 60)))
          ((< delta 86400) (format "%dh ago" (/ delta 3600)))
          ((< delta (* 30 86400)) (format "%dd ago" (/ delta 86400)))
          ((< delta (* 365 86400))
           (format "%dmo ago" (/ delta (* 30 86400))))
          (t (format "%dy ago" (/ delta (* 365 86400))))))
        (_
         ;; `smart': today -> HH:MM, <=180d -> Mon DD, older -> YYYY-MM-DD
         (let* ((today (/ now 86400))
                (day (/ unix-secs 86400)))
           (cond
            ((and (= day today) (>= delta 0) (< delta 86400))
             (format-time-string "%H:%M" (seconds-to-time unix-secs)))
            ((and (>= delta 0) (< delta (* 180 86400)))
             (let ((key (list 'smart-short day nil)))
               (or (gethash key nnus-render--date-cache)
                   (puthash key
                            (format-time-string
                             "%b %d" (seconds-to-time unix-secs))
                            nnus-render--date-cache))))
            (t
             (let ((key (list 'iso day nil)))
               (or (gethash key nnus-render--date-cache)
                   (puthash key
                            (format-time-string
                             "%Y-%m-%d"
                             (seconds-to-time unix-secs) t)
                            nnus-render--date-cache)))))))))))

(defun nnus-render-format-author (raw &optional style)
  "Format RFC 5322 From string RAW according to STYLE.
STYLE is `name-or-address' (default), `name-only', or `address-only'."
  (let* ((clean (string-trim
                 (if (stringp raw)
                     (replace-regexp-in-string "[\r\n\t]+" " " raw)
                   "")))
         (name nil)
         (addr nil))
    (cond
     ((string-match
       "\\`\"?\\([^\"<]+?\\)\"?[ \t]*<\\([^>]+\\)>\\'" clean)
      (setq name (string-trim (match-string 1 clean))
            addr (string-trim (match-string 2 clean))))
     ((string-match "\\`<\\([^>]+\\)>\\'" clean)
      (setq addr (string-trim (match-string 1 clean))))
     ((string-match "\\`\\([^ \t(]+@[^ \t(]+\\)[ \t]*(\\([^)]+\\))\\'"
                    clean)
      (setq addr (string-trim (match-string 1 clean))
            name (string-trim (match-string 2 clean))))
     ((string-match-p "@" clean)
      (setq addr clean))
     (t
      (setq name clean)))
    (pcase style
      ('address-only (or addr name clean))
      ('name-only
       (or (and name (not (string-empty-p name)) name)
           (and addr
                (if (string-match "\\`\\([^@]+\\)@" addr)
                    (match-string 1 addr)
                  addr))
           clean))
      (_
       (or (and name (not (string-empty-p name)) name)
           addr
           clean)))))

(defun nnus-render-format-guide
    (guide style &optional collapsed-p frame)
  "Style daemon tree GUIDE string for STYLE and COLLAPSED-P on FRAME.
STYLE is `auto', `unicode', `ascii', or `compact'."
  (let* ((eff (if (or (null style) (eq style 'auto))
                  (if (eq (nnus-render-effective-glyph-style frame)
                          'ascii)
                      'ascii
                    'unicode)
                style))
         (g (if (stringp guide) guide ""))
         (styled
          (pcase eff
            ('ascii
             (let ((s (replace-regexp-in-string "├─" "+-" g t t)))
               (setq s (replace-regexp-in-string "└─" "`-" s t t))
               (replace-regexp-in-string "│" "|" s t t)))
            ('compact
             (let ((s (replace-regexp-in-string "├─" "├" g t t)))
               (setq s (replace-regexp-in-string "└─" "└" s t t))
               (replace-regexp-in-string "│ " "│" s t t)))
            (_ g))))
    (if collapsed-p
        (let ((fold (if (eq eff 'ascii) "[+] " "▸ ")))
          (concat styled fold))
      styled)))

;;;; Declarative Column Width Solver

(defun nnus-render-resolve-columns (specs total-width &optional gap)
  "Resolve declarative column SPECS to display offsets within TOTAL-WIDTH.
Each element of SPECS is `(ID WIDTH-OR-PLIST ...)' where fixed specs
take an integer width `(author 18)' and grow specs take `:grow t'
with optional `:min N' and `:max N'.  GAP is the inter-column gap
in display columns (default 1).

Returns a list of plists `(:id ID :col COL :width W :align ALIGN)'."
  (let* ((sep (or gap 1))
         (n (length specs))
         (usable (max 10 (- (max 24 total-width)
                            (* sep (max 0 (1- n))))))
         (fixed-sum 0)
         (grow-count 0)
         (parsed nil))
    (dolist (sp specs)
      (let* ((id (car sp))
             (rest (cdr sp))
             (is-int (integerp (car rest)))
             (w (if is-int (max 1 (car rest)) 0))
             (plist (if is-int (cdr rest) rest))
             (grow (plist-get plist :grow))
             (min-w (or (plist-get plist :min) (if grow 12 w)))
             (max-w (plist-get plist :max))
             (align (or (plist-get plist :align) 'left)))
        (if grow
            (setq grow-count (1+ grow-count))
          (setq fixed-sum (+ fixed-sum w)))
        (push (list :id id :grow grow :width w
                    :min min-w :max max-w :align align)
              parsed)))
    (setq parsed (nreverse parsed))
    ;; Shrink fixed columns proportionally only if window is very tight.
    (let ((min-grow (* grow-count 12)))
      (when (> (+ fixed-sum min-grow) usable)
        (let ((excess (- (+ fixed-sum min-grow) usable)))
          (dolist (item parsed)
            (when (and (not (plist-get item :grow)) (> excess 0))
              (let* ((cur (plist-get item :width))
                     (floor-w (max 2 (min cur (plist-get item :min))))
                     (cut (min excess (- cur floor-w))))
                (when (> cut 0)
                  (plist-put item :width (- cur cut))
                  (setq fixed-sum (- fixed-sum cut)
                        excess (- excess cut)))))))))
    ;; Distribute remaining width across grow columns.
    (let ((rem (max 0 (- usable fixed-sum)))
          (col 0)
          (out nil))
      (dolist (item parsed)
        (let ((w (if (plist-get item :grow)
                     (let* ((share (if (> grow-count 0)
                                       (/ rem grow-count)
                                     rem))
                            (lo (plist-get item :min))
                            (hi (plist-get item :max))
                            (clamped (max (min lo (max 6 rem)) share)))
                       (if (and hi (> clamped hi)) hi clamped))
                   (plist-get item :width))))
          (push (list :id (plist-get item :id)
                      :col col
                      :width (max 1 w)
                      :align (plist-get item :align))
                out)
          (setq col (+ col (max 1 w) sep))))
      (nreverse out))))

;;;; Theme-Derived Subtle GUI Surface Tinting

(defun nnus-render-refresh-surface-tint (&rest _args)
  "Update `nnus-surface-card' background subtly from the active theme.
Uses Emacs built-in `color-blend' on graphic frames when
`nnus-ui-surface-tint' is non-nil; resets to `unspecified' on TTY
or when surface tinting is disabled."
  (let ((tinted nil))
    (when (and nnus-ui-surface-tint
               (display-graphic-p)
               (fboundp 'color-blend))
      (let* ((bg (face-background 'default nil t))
             (fg (face-foreground 'default nil t))
             (bg-rgb (and (stringp bg) (color-name-to-rgb bg)))
             (fg-rgb (and (stringp fg) (color-name-to-rgb fg))))
        (when (and bg-rgb fg-rgb)
          (let* ((mixed (color-blend bg-rgb fg-rgb 0.93))
                 (hex (apply #'color-rgb-to-hex (append mixed '(2)))))
            (set-face-attribute 'nnus-surface-card nil :background hex)
            (setq tinted t)))))
    (unless tinted
      (set-face-attribute 'nnus-surface-card nil
                          :background 'unspecified))
    tinted))

(defun nnus-render-activate-theme-sync ()
  "Install theme-change synchronization for nnus UI caches once."
  (unless nnus-render--theme-hook-installed
    (setq nnus-render--theme-hook-installed t)
    (when (boundp 'enable-theme-functions)
      (add-hook 'enable-theme-functions
                #'nnus-render-refresh-surface-tint)))
  (nnus-render-refresh-surface-tint))

(provide 'nnus-render)
;;; nnus-render.el ends here
