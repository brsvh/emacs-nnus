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
;; - Sticky four-zone `header-line-format' layout for general views
;;   and a memoized priority-filtered two-zone header-line engine for
;;   `*nnus-summary*' sized cleanly for 72/80/120+ columns without
;;   calling `string-pixel-width'.
;; - Pre-cached tri-mode glyph tables (`unicode' on GUI, `ascii' on
;;   TTY, and optional soft `nerd-icons' integration with `:family'
;;   preservation and automatic fallback to `unicode' when absent).
;; - Pre-cached `2ch' slot cells, O(1) 16-state `article.mime_class'
;;   badge lookup, `(space :align-to COL)' / `(- right OFFSET)'
;;   spacers, fast prose soft wrapping (`nnus-render-wrap-text'), smart
;;   calendar-year dates, author/group/label/byte formatters, and
;;   theme-derived GUI surface tinting via Emacs built-in
;;   `color-blend'.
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
  "When non-nil, display a sticky `header-line-format'.
Removes the duplicated in-buffer title line across all seven nnus
views.  Set to nil to keep the classic in-buffer first-line header."
  :type 'boolean
  :group 'nnus-ui)

(defcustom nnus-ui-surface-tint t
  "When non-nil, derive subtle GUI surface tints from the theme.
On graphic frames, blends `default' background with theme accent and
status foreground colors using built-in `color-blend' to style cards,
focused rows, and banners without hardcoded RGB values.  Disabled
automatically on TTY frames."
  :type 'boolean
  :set (lambda (sym val)
         (set-default sym (not (null val)))
         (when (fboundp 'nnus-render-refresh-surface-tint)
           (nnus-render-refresh-surface-tint)))
  :group 'nnus-ui)

;;;; Pre-Cached Spacer, Slot, and Glyph Tables

(defvar nnus-render--spacer-cache (make-hash-table :test 'equal)
  "Cache mapping column numbers to `(space :align-to COL)' spacers.")

(defvar nnus-render--right-spacer-cache (make-hash-table :test 'equal)
  "Cache mapping offsets to `(- right OFFSET)' alignment spacers.")

(defvar nnus-render--slot-cell-cache (make-hash-table :test 'equal)
  "Cache mapping `(STYLE KEY FACE)' to pre-formatted `2ch' cells.")

(defvar nnus-render--nerd-families (make-hash-table :test 'eq)
  "Map from glyph symbol keys to extracted Nerd Font `:family' names.")

(defvar nnus-render--header-zones-key nil
  "Last cache key for memoized `nnus-render-header-line-zones'.")

(defvar nnus-render--header-zones-val nil
  "Last cached header-line string from `nnus-render-header-line-zones'.")

(defvar nnus-render--wrap-scratch nil
  "Reusable hidden scratch buffer for `nnus-render-wrap-text'.")

(defvar nnus-render--glyph-unicode
  '((active-bar . "┃")
    (process . "☑")
    (score-high . "↑")
    (score-low . "↓")
    (sync-failed . "✕")
    (sync-pending . "⟳")
    (remote-absent . "⊘")
    (persistent . "▣")
    (downloadable . "⇣")
    (undownloaded . "·")
    (replied-forwarded . "⇄")
    (replied . "↶")
    (forwarded . "↷")
    (saved . "↓")
    (spam . "⚠")
    (canceled . "⊘")
    (sparse . "⋯")
    (ticked . "★")
    (dormant . "☾")
    (expirable . "◷")
    (killed . "×")
    (unseen . "✦")
    (unread . "•")
    (read . "◦")
    (draft . "✎")
    (draft-hold . "↛")
    (queue-delayed . "◷")
    (queue-sending . "→")
    (queue-retry . "⟳")
    (queue-failed . "✕")
    (queue-uncertain . "?")
    (attachment . "⊞")
    (patch . "±")
    (signed . "✓")
    (signed-bad . "✗")
    (signed-unknown . "?")
    (encrypted . "◈")
    (decrypted . "◇")
    (importance-high . "!")
    (calendar . "▦")
    (calendar-cancel . "✕")
    (revision . "Δ")
    (thread-folded . "▸")
    (total . "≈")
    (undated . "⚠")
    ;; Non-Summary shared UI glyphs
    (topic-open . "▾")
    (topic-closed . "▸")
    (server-open . "•")
    (server-closed . "◦")
    (server-offline . "·")
    (server-denied . "✕")
    (server-error . "!")
    (server-opening . "◐")
    (proto-nntp . "§")
    (proto-mail . "✉")
    (proto-imap . "✉")
    (proto-maildir . "▤")
    (proto-feed . "◉")
    (proto-search . "⌕")
    (proto-queue . "◷")
    (proto-drafts . "✎")
    (proto-archive . "▣")
    (proto-nndoc . "☰")
    (proto-local . "▣")
    (role-inbox . "⇩")
    (role-sent . "→")
    (role-drafts . "✎")
    (role-trash . "×")
    (role-junk . "⚠")
    (role-archive . "▣")
    (role-all . "≈")
    (imap-idle . "↯")
    (auth-needed . "◈")
    (group-error . "✕")
    (groups-total . "≈")
    (sep-h . "─")
    (quote-bar . "│")
    ;; Article, HTML, privacy, and security glyphs
    (html-webkit . "◈")
    (html-text . "≡")
    (html-source . "<>")
    (external-link . "↗")
    (image-blocked . "⊘")
    (privacy-shield . "⛨")
    (light-paper . "☀")
    (dark-theme . "☾")
    (enclosure . "♪")
    (feed-link . "↗")
    (warn-icon . "⚠")
    (cloud-download . "⇣")
    (certificate . "✓")
    (code-tags . "‹›"))
  "Built-in zero-dependency Unicode glyph alist.")

(defvar nnus-render--glyph-ascii
  '((active-bar . ">")
    (process . "#")
    (score-high . "+")
    (score-low . "-")
    (sync-failed . "!")
    (sync-pending . "~")
    (remote-absent . "x")
    (persistent . "*")
    (downloadable . "%")
    (undownloaded . "-")
    (replied-forwarded . "R")
    (replied . "A")
    (forwarded . "F")
    (saved . "S")
    (spam . "$")
    (canceled . "G")
    (sparse . "Q")
    (ticked . "!")
    (dormant . "?")
    (expirable . "E")
    (killed . "K")
    (unseen . ".")
    (unread . "*")
    (read . "O")
    (draft . "D")
    (draft-hold . "=")
    (queue-delayed . "Q")
    (queue-sending . ">")
    (queue-retry . "~")
    (queue-failed . "!")
    (queue-uncertain . "?")
    (attachment . "@")
    (patch . "+")
    (signed . "S")
    (signed-bad . "!")
    (signed-unknown . "?")
    (encrypted . "C")
    (decrypted . "D")
    (importance-high . "!")
    (calendar . "c")
    (calendar-cancel . "x")
    (revision . "v")
    (thread-folded . "+")
    (total . "#")
    (undated . "!")
    ;; Non-Summary shared UI glyphs
    (topic-open . "v")
    (topic-closed . ">")
    (server-open . "*")
    (server-closed . "-")
    (server-offline . "o")
    (server-denied . "x")
    (server-error . "!")
    (server-opening . "~")
    (proto-nntp . "N")
    (proto-mail . "M")
    (proto-imap . "I")
    (proto-maildir . "M")
    (proto-feed . "F")
    (proto-search . "S")
    (proto-queue . "Q")
    (proto-drafts . "D")
    (proto-archive . "A")
    (proto-nndoc . "C")
    (proto-local . "L")
    (role-inbox . "I")
    (role-sent . ">")
    (role-drafts . "D")
    (role-trash . "X")
    (role-junk . "$")
    (role-archive . "A")
    (role-all . "*")
    (imap-idle . "~")
    (auth-needed . "?")
    (group-error . "!")
    (groups-total . "#")
    (sep-h . "-")
    (quote-bar . "|")
    ;; Article, HTML, privacy, and security glyphs
    (html-webkit . "W")
    (html-text . "T")
    (html-source . "H")
    (external-link . "^")
    (image-blocked . "!")
    (privacy-shield . "P")
    (light-paper . "L")
    (dark-theme . "D")
    (enclosure . "A")
    (feed-link . ">")
    (warn-icon . "!")
    (cloud-download . "v")
    (certificate . "S")
    (code-tags . "<"))
  "Built-in zero-dependency ASCII glyph alist.")

(defvar nnus-render--nerd-specs
  '((process md "nf-md-selection_multiple")
    (score-high md "nf-md-arrow_up_bold")
    (score-low md "nf-md-arrow_down_bold")
    (sync-failed md "nf-md-sync_alert")
    (sync-pending md "nf-md-sync")
    (remote-absent md "nf-md-cloud_off_outline")
    (persistent md "nf-md-pin")
    (downloadable md "nf-md-download")
    (undownloaded md "nf-md-cloud_outline")
    (replied-forwarded md "nf-md-reply_all")
    (replied md "nf-md-reply")
    (forwarded md "nf-md-forward")
    (saved md "nf-md-content_save_outline")
    (spam md "nf-md-shield_alert_outline")
    (canceled md "nf-md-cancel")
    (sparse md "nf-md-file_hidden")
    (ticked md "nf-md-star")
    (dormant md "nf-md-sleep")
    (expirable md "nf-md-calendar_clock_outline")
    (killed md "nf-md-close_circle_outline")
    (unseen md "nf-md-new_box")
    (unread md "nf-md-email")
    (read md "nf-md-email_open_outline")
    (draft md "nf-md-email_edit_outline")
    (draft-hold md "nf-md-email_off_outline")
    (queue-delayed md "nf-md-send_clock_outline")
    (queue-sending md "nf-md-send")
    (queue-retry md "nf-md-reload_alert")
    (queue-failed md "nf-md-alert_circle_outline")
    (queue-uncertain md "nf-md-help_circle_outline")
    (attachment md "nf-md-paperclip")
    (patch md "nf-md-file_compare")
    (signed md "nf-md-shield_check_outline")
    (signed-bad md "nf-md-shield_alert_outline")
    (signed-unknown md "nf-md-shield_half_full")
    (encrypted md "nf-md-lock_outline")
    (decrypted md "nf-md-lock_open_outline")
    (importance-high md "nf-md-exclamation_thick")
    (calendar md "nf-md-calendar")
    (calendar-cancel md "nf-md-calendar_remove_outline")
    (revision md "nf-md-history")
    (thread-folded md "nf-md-chevron_right")
    (total md "nf-md-email_multiple_outline")
    (undated md "nf-md-calendar_alert")
    ;; Non-Summary shared UI glyphs
    (topic-open md "nf-md-chevron_down")
    (topic-closed md "nf-md-chevron_right")
    (server-open md "nf-md-check_circle_outline")
    (server-closed md "nf-md-circle_outline")
    (server-offline md "nf-md-cloud_off_outline")
    (server-denied md "nf-md-cancel")
    (server-error md "nf-md-alert_circle_outline")
    (server-opening md "nf-md-sync")
    (proto-nntp md "nf-md-newspaper_variant_outline")
    (proto-mail md "nf-md-email_outline")
    (proto-imap md "nf-md-email_outline")
    (proto-maildir md "nf-md-folder_outline")
    (proto-feed md "nf-md-rss")
    (proto-search md "nf-md-magnify")
    (proto-queue md "nf-md-send_clock_outline")
    (proto-drafts md "nf-md-email_edit_outline")
    (proto-archive md "nf-md-archive_outline")
    (proto-nndoc md "nf-md-file_document_outline")
    (proto-local md "nf-md-archive_outline")
    (role-inbox md "nf-md-inbox_arrow_down_outline")
    (role-sent md "nf-md-send_outline")
    (role-drafts md "nf-md-email_edit_outline")
    (role-trash md "nf-md-trash_can_outline")
    (role-junk md "nf-md-shield_alert_outline")
    (role-archive md "nf-md-archive_outline")
    (role-all md "nf-md-email_multiple_outline")
    (imap-idle md "nf-md-lightning_bolt")
    (auth-needed md "nf-md-key_outline")
    (group-error md "nf-md-alert_circle_outline")
    (groups-total md "nf-md-folder_multiple_outline")
    ;; Article, HTML, privacy, and security glyphs
    (html-webkit md "nf-md-web")
    (html-text md "nf-md-text_box_outline")
    (html-source md "nf-md-file_code_outline")
    (external-link md "nf-md-open_in_new")
    (image-blocked md "nf-md-image_off_outline")
    (privacy-shield md "nf-md-shield_lock_outline")
    (light-paper md "nf-md-weather_sunny")
    (dark-theme md "nf-md-weather_night")
    (enclosure md "nf-md-headphones")
    (feed-link md "nf-md-link_variant")
    (warn-icon md "nf-md-alert_outline")
    (cloud-download md "nf-md-cloud_download_outline")
    (certificate md "nf-md-certificate_outline")
    (code-tags md "nf-md-code_tags"))
  "Optional `nerd-icons' glyph specifications cached once on demand.")

(defvar nnus-render--glyph-tables (make-hash-table :test 'eq)
  "Pre-cached hash tables keyed by resolved style symbol.")

(defvar nnus-render--mime-badge-cache (make-hash-table :test 'eq)
  "Pre-cached 16-entry `mime_class' badge vectors per glyph style.")

(defvar nnus-render--date-cache (make-hash-table :test 'equal)
  "Pre-cached formatted date strings keyed by `(STYLE DAY FORMAT)'.")

(defvar nnus-render--year-cache (make-hash-table :test 'eql)
  "Pre-cached calendar year keyed by UTC day number.")

(defvar nnus-render--theme-hook-installed nil
  "Non-nil once `nnus-render-refresh-surface-tint' is on theme hooks.")

(defun nnus-render-clear-caches ()
  "Clear pre-cached glyph, slot, badge, date, spacer, and header maps."
  (clrhash nnus-render--glyph-tables)
  (clrhash nnus-render--nerd-families)
  (clrhash nnus-render--slot-cell-cache)
  (clrhash nnus-render--mime-badge-cache)
  (clrhash nnus-render--date-cache)
  (clrhash nnus-render--year-cache)
  (clrhash nnus-render--spacer-cache)
  (clrhash nnus-render--right-spacer-cache)
  (setq nnus-render--header-zones-key nil
        nnus-render--header-zones-val nil))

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

(defun nnus-render--extract-face-family (face-prop)
  "Extract `:family' string from FACE-PROP returned by `nerd-icons'."
  (cond
   ((and (consp face-prop) (keywordp (car face-prop)))
    (plist-get face-prop :family))
   ((listp face-prop)
    (let ((found nil))
      (dolist (el face-prop found)
        (when (and (not found) (consp el) (keywordp (car el)))
          (setq found (plist-get el :family))))))
   (t nil)))

(defun nnus-render--resolve-nerd-glyph (spec)
  "Evaluate a single `nerd-icons' SPEC safely, preserving `:family'."
  (let ((key (car spec))
        (kind (nth 1 spec))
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
            (let* ((fprop (get-text-property 0 'face s))
                   (fam (nnus-render--extract-face-family fprop)))
              (when (stringp fam)
                (puthash key fam nnus-render--nerd-families))
              (copy-sequence s))))
      (error nil))))

(defun nnus-render--build-glyph-table (style)
  "Construct a fast hash table of glyph strings for resolved STYLE."
  (let ((tbl (make-hash-table :test 'eq :size 80))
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

(defun nnus-render-glyph-face (face key &optional style frame)
  "Compose FACE with any Nerd Font `:family' required by KEY.
STYLE and FRAME select the effective glyph style.  Returns a face
list `(FACE (:family FAM))' when STYLE is `nerd-icons' and KEY
carries a font family, so subsequent text-property painting preserves
the Nerd Font glyph family alongside semantic foreground colors."
  (let ((eff (or style (nnus-render-effective-glyph-style frame))))
    (if (eq eff 'nerd-icons)
        (progn
          (nnus-render-glyph-table eff frame)
          (let ((fam (gethash key nnus-render--nerd-families)))
            (if (stringp fam)
                (list face (list :family fam))
              face)))
      face)))

(defun nnus-render-slot-cell (key face &optional style frame)
  "Return a pre-cached `2ch' cell string for KEY styled with FACE.
STYLE and FRAME select the resolved glyph preset.  Composes any Nerd
Font `:family' with FACE and never calls `string-pixel-width'."
  (let* ((eff (or style (nnus-render-effective-glyph-style frame)))
         (ckey (list eff key face)))
    (or (gethash ckey nnus-render--slot-cell-cache)
        (let* ((tbl (nnus-render-glyph-table eff frame))
               (g (nnus-render-glyph key tbl))
               (cface (nnus-render-glyph-face face key eff frame))
               (txt (if (string-empty-p g)
                        "  "
                      (concat (propertize g 'face cface) " "))))
          (puthash ckey txt nnus-render--slot-cell-cache)))))

(defun nnus-render-align-spacer (col)
  "Return a cached single-space string aligned to display column COL."
  (let ((c (if (numberp col) (max 0 col) 0)))
    (or (gethash c nnus-render--spacer-cache)
        (puthash c
                 (propertize " " 'display (list 'space :align-to c))
                 nnus-render--spacer-cache))))

(defun nnus-render-align-right-spacer (offset)
  "Return a cached space aligned OFFSET columns left of right edge."
  (let ((off (if (numberp offset) (max 0 offset) 0)))
    (or (gethash off nnus-render--right-spacer-cache)
        (puthash
         off
         (propertize
          " " 'display (list 'space :align-to (list '- 'right off)))
         nnus-render--right-spacer-cache))))

(defun nnus-render-fit-width (text max-width &optional ascii-p)
  "Truncate TEXT to at most MAX-WIDTH display columns cleanly.
Uses `truncate-string-to-width' and never calls `string-pixel-width'.
When ASCII-P is non-nil, uses `~' instead of `…'."
  (let* ((clean (if (stringp text) text ""))
         (limit (max 1 max-width))
         (ell (if ascii-p "~" "…")))
    (if (<= (string-width clean) limit)
        clean
      (truncate-string-to-width
       clean limit nil nil (if (> limit 1) ell nil)))))

;;;; Fast Prose Soft Wrapping (Shared by Article and Summary Banners)

(defun nnus-render--wrap-buffer ()
  "Return a reusable hidden scratch buffer for `nnus-render-wrap-text'."
  (or (and (buffer-live-p nnus-render--wrap-scratch)
           nnus-render--wrap-scratch)
      (setq nnus-render--wrap-scratch
            (let ((b (generate-new-buffer " *nnus-wrap*")))
              (with-current-buffer b
                (buffer-disable-undo))
              b))))

(defun nnus-render-wrap-text (text width &optional prefix)
  "Soft-wrap TEXT to WIDTH display columns using C column primitives.
Hard newlines are preserved; long lines break at the last blank
before WIDTH, or hard-break at WIDTH when no blank exists (for
example continuous CJK runs or long URLs).  Tabs are expanded first.
When PREFIX is a string, repeat it on continuation lines; when PREFIX
is `quote', preserve each line's own leading `>' citation prefix."
  (let ((col (max 16 (or width 72)))
        (buf (nnus-render--wrap-buffer)))
    (with-current-buffer buf
      (erase-buffer)
      (insert (or text ""))
      (untabify (point-min) (point-max))
      (goto-char (point-min))
      (while (not (eobp))
        (let* ((bol (point))
               (line-prefix
                (cond
                 ((eq prefix 'quote)
                  (if (looking-at "[ \t]*\\(?:>[ \t]*\\)+")
                      (let ((m (match-string 0)))
                        (if (< (string-width m) (- col 8))
                            m
                          ""))
                    ""))
                 ((stringp prefix) prefix)
                 (t "")))
               (plen (length line-prefix)))
          (while (progn (move-to-column col) (not (eolp)))
            (when (> (current-column) col)
              (backward-char))
            (when (<= (point) (+ bol plen))
              (goto-char (+ bol plen))
              (unless (eolp)
                (forward-char 1)))
            (let ((brk (point)))
              (skip-chars-backward "^ \t" (+ bol plen))
              (if (> (point) (+ bol plen))
                  (progn
                    (delete-horizontal-space)
                    (insert "\n"))
                (goto-char brk)
                (insert "\n"))
              (when (> plen 0)
                (insert line-prefix))
              (setq bol (line-beginning-position)))))
        (forward-line 1))
      (buffer-string))))

;;;; Shared Pure Formatting & Truncation Helpers (Zero Pixel Width)

(defun nnus-render-abbreviate-group (name max-width &optional ascii-p)
  "Abbreviate dotted group NAME like Gnus `%g' to fit MAX-WIDTH.
Leading dot-separated segments collapse to their initial letter until
the name fits; when ASCII-P is non-nil, uses `~' instead of `…'."
  (let* ((raw (if (stringp name) name ""))
         (limit (max 1 max-width)))
    (if (<= (string-width raw) limit)
        raw
      (let* ((parts (split-string raw "\\." nil))
             (n (length parts)))
        (if (< n 3)
            (nnus-render-fit-width raw limit ascii-p)
          (let ((vec (vconcat parts))
                (i 0)
                (cand raw))
            (while (and (< i (1- n))
                        (> (string-width cand) limit))
              (let ((seg (aref vec i)))
                (when (> (length seg) 1)
                  (aset vec i (substring seg 0 1))
                  (setq cand (mapconcat #'identity
                                        (append vec nil) "."))))
              (setq i (1+ i)))
            (nnus-render-fit-width cand limit ascii-p)))))))

(defun nnus-render-truncate-middle (text max-width &optional ascii-p)
  "Ellipsize TEXT in the middle to fit MAX-WIDTH display columns.
Preserves prefix and suffix for paths, archives, and URLs; when
ASCII-P is non-nil, uses `~' as the ellipsis."
  (let* ((raw (if (stringp text) text ""))
         (limit (max 1 max-width))
         (ell (if ascii-p "~" "…")))
    (cond
     ((<= (string-width raw) limit) raw)
     ((<= limit 3) (nnus-render-fit-width raw limit ascii-p))
     (t
      (let* ((body (- limit 1))
             (head-w (/ (1+ body) 2))
             (tail-w (- body head-w))
             (head (truncate-string-to-width raw head-w))
             (chars (string-to-list raw))
             (rev (nreverse chars))
             (acc nil)
             (tw 0))
        (while (and rev (< tw tail-w))
          (let* ((ch (car rev))
                 (cw (char-width ch)))
            (if (<= (+ tw cw) tail-w)
                (progn
                  (push ch acc)
                  (setq tw (+ tw cw)))
              (setq rev nil)))
          (setq rev (cdr rev)))
        (concat head ell (apply #'string acc)))))))

(defun nnus-render-compact-count (n)
  "Format non-negative integer N compactly (`1.3k', `12k', `1.2M')."
  (let ((v (if (integerp n) (max 0 n) 0)))
    (cond
     ((< v 1000) (number-to-string v))
     ((< v 10000)
      (format "%.1fk" (/ (float v) 1000.0)))
     ((< v 1000000)
      (format "%dk" (/ (+ v 500) 1000)))
     (t
      (format "%.1fM" (/ (float v) 1000000.0))))))

(defun nnus-render-format-labels (labels max-width &optional ascii-p)
  "Format list or vector of LABELS within MAX-WIDTH on tag boundaries.
Overflowing labels summarize as ` +N'; only truncates (honoring
ASCII-P) when the first label alone exceeds MAX-WIDTH."
  (let* ((items (seq-filter
                 (lambda (s) (and (stringp s) (not (string-empty-p s))))
                 (if (vectorp labels) (append labels nil) labels)))
         (total (length items))
         (limit (max 1 max-width)))
    (cond
     ((= total 0) "")
     (t
      (let ((first (car items)))
        (if (> (string-width first) limit)
            (if (= total 1)
                (nnus-render-fit-width first limit ascii-p)
              (let* ((sfx (format " +%d" (1- total)))
                     (sw (string-width sfx)))
                (if (> limit (+ sw 2))
                    (concat (nnus-render-fit-width
                             first (- limit sw) ascii-p)
                            sfx)
                  (nnus-render-fit-width first limit ascii-p))))
          (let ((acc first)
                (used (string-width first))
                (rest (cdr items))
                (rem (1- total)))
            (while rest
              (let* ((next (car rest))
                     (add-w (+ 1 (string-width next)))
                     (next-rem (1- rem))
                     (sfx-w (if (> next-rem 0)
                                (string-width
                                 (format " +%d" next-rem))
                              0)))
                (if (<= (+ used add-w sfx-w) limit)
                    (setq acc (concat acc "," next)
                          used (+ used add-w)
                          rem next-rem
                          rest (cdr rest))
                  (setq acc (concat acc (format " +%d" rem))
                        rest nil))))
            acc)))))))

(defun nnus-render-format-bytes (bytes)
  "Format non-negative integer BYTES as compact human-readable size."
  (cond
   ((not (and (integerp bytes) (> bytes 0))) "")
   ((< bytes 1024) (format "%dB" bytes))
   ((< bytes (* 10 1024))
    (format "%.1fK" (/ (float bytes) 1024.0)))
   ((< bytes (* 1024 1024))
    (format "%dK" (/ (+ bytes 512) 1024)))
   ((< bytes (* 10 1024 1024))
    (format "%.1fM" (/ (float bytes) (* 1024.0 1024.0))))
   (t
    (format "%dM" (/ (+ bytes (* 512 1024)) (* 1024 1024))))))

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
            (let* ((key (nth 1 spec))
                   (g (nnus-render-glyph key tbl))
                   (cface (nnus-render-glyph-face
                           (nth 2 spec) key style)))
              (when (and (stringp g) (not (string-empty-p g)))
                (when (> off 0)
                  (push " " parts)
                  (setq off (1+ off)))
                (push (list off (+ off (length g)) cface) spans)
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

;;;; Sticky Four-Zone `header-line-format' (General Views)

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

;;;; Structured Two-Zone Summary `header-line-format' (Memoized)

(defun nnus-render--format-header-stats
    (unread shown width gstyle tbl &optional total-icon)
  "Build right-side stats string for UNREAD, SHOWN, WIDTH, GSTYLE, TBL.
Optional TOTAL-ICON overrides the total glyph key (default `total')."
  (let* ((narrow-p (<= width 90))
         (tkey (or total-icon 'total))
         (u-g (propertize
               (nnus-render-glyph 'unread tbl)
               'face (nnus-render-glyph-face
                      'nnus-header-line-unread 'unread gstyle)))
         (t-g (propertize
               (nnus-render-glyph tkey tbl)
               'face (nnus-render-glyph-face
                      'nnus-ui-muted tkey gstyle)))
         (shown-s (propertize
                   (nnus-render-compact-count (or shown 0))
                   'face 'nnus-header-line-action-value)))
    (if (integerp unread)
        (let ((u-s (propertize
                    (nnus-render-compact-count unread)
                    'face (if (> unread 0)
                              'nnus-header-line-unread
                            'nnus-header-line-action-value))))
          (if narrow-p
              (concat u-g " " u-s
                      (propertize "/" 'face 'nnus-ui-muted)
                      shown-s)
            (concat u-g " " u-s "  " t-g " " shown-s)))
      (concat t-g " " shown-s))))

(defun nnus-render--filter-header-extras (extras standalone-p)
  "Filter header-line EXTRAS according to STANDALONE-P frame state.
Each element is `(PRIORITY TEXT FACE . PROPS)'.  Items carrying
`:standalone-only t' appear only when STANDALONE-P is non-nil;
items carrying `:split-only t' appear only when STANDALONE-P is nil."
  (let ((kept nil))
    (dolist (item extras)
      (let* ((props (nthcdr 3 item))
             (only-alone (plist-get props :standalone-only))
             (only-split (plist-get props :split-only)))
        (when (and (or (not only-alone) standalone-p)
                   (or (not only-split) (not standalone-p)))
          (push item kept))))
    (nreverse kept)))

(defun nnus-render--format-header-extras
    (extras budget ascii-p &optional standalone-p)
  "Pack priority-sorted EXTRAS within BUDGET display columns.
Each item in EXTRAS is `(PRIORITY TEXT FACE . PROPS)'.  Lower
numeric PRIORITY is higher urgency.  When ASCII-P is non-nil, uses
` | ' as separator.  STANDALONE-P filters `:standalone-only' and
`:split-only' entries.  Returns propertized string or empty."
  (let ((filtered (nnus-render--filter-header-extras
                   extras standalone-p)))
    (if (or (null filtered) (<= budget 4))
        ""
      (let* ((sorted (sort (copy-sequence filtered)
                           (lambda (a b) (< (car a) (car b)))))
             (sep (propertize (if ascii-p " | " " · ")
                              'face 'nnus-ui-muted))
             (sep-w 3)
             (parts nil)
             (used 0))
        (dolist (item sorted)
          (let* ((txt (nth 1 item))
                 (face (or (nth 2 item) 'nnus-header-line-extra))
                 (tw (string-width txt))
                 (need (if parts (+ sep-w tw) tw)))
            (cond
             ((<= (+ used need) budget)
              (when parts (push sep parts))
              (push (propertize txt 'face face) parts)
              (setq used (+ used need)))
             ((null parts)
              (let ((cut (nnus-render-fit-width txt budget ascii-p)))
                (push (propertize cut 'face face) parts)
                (setq used (string-width cut)))))))
        (if parts (apply #'concat (nreverse parts)) "")))))

(defun nnus-render--format-header-stats-spec (spec width gstyle tbl)
  "Return right-docked stats string from SPEC for WIDTH, GSTYLE, TBL.
When SPEC provides `:stats-text', `:stats-wide', or `:stats-narrow',
format that text with `nnus-header-line-stats'; otherwise format
`:unread' and `:shown' counters."
  (let ((custom (or (if (<= width 90)
                        (plist-get spec :stats-narrow)
                      (plist-get spec :stats-wide))
                    (plist-get spec :stats-text))))
    (if (stringp custom)
        (propertize custom 'face 'nnus-header-line-stats)
      (nnus-render--format-header-stats
       (plist-get spec :unread)
       (plist-get spec :shown)
       width gstyle tbl
       (plist-get spec :total-icon)))))

(defun nnus-render-header-line-zones (spec &optional width)
  "Format two-zone sticky header-line from SPEC within WIDTH columns.
SPEC is a plist with keys `:action-label', `:action-value',
`:action-face', `:info-label', `:info-value', `:extras' (list of
`(PRIORITY TEXT FACE . PROPS)'), `:unread' (integer or nil), `:shown'
\(integer), optional `:style', optional `:total-icon' (default
`total'), optional `:standalone-p', optional `:stats-text' /
`:stats-wide' / `:stats-narrow', and optional `:sidebar-threshold' /
`:sidebar-label' / `:sidebar-face' for compact narrow-sidebar
rendering.  Results are single-slot memoized for O(1) `redisplay'
and never call `string-pixel-width'."
  (let* ((w (max 20 (or width (window-body-width) 80)))
         (gstyle (or (plist-get spec :style)
                     (nnus-render-effective-glyph-style)))
         (mkey (list w gstyle spec)))
    (if (equal mkey nnus-render--header-zones-key)
        nnus-render--header-zones-val
      (let* ((ascii-p (eq gstyle 'ascii))
             (tbl (nnus-render-glyph-table gstyle))
             (sb-thresh (plist-get spec :sidebar-threshold))
             (res
              (if (and (integerp sb-thresh) (<= w sb-thresh))
                  (let* ((unread (or (plist-get spec :unread) 0))
                         (u-g (propertize
                               (nnus-render-glyph 'unread tbl)
                               'face (nnus-render-glyph-face
                                      'nnus-header-line-unread
                                      'unread gstyle)))
                         (u-s (propertize
                               (nnus-render-compact-count unread)
                               'face (if (> unread 0)
                                         'nnus-header-line-unread
                                       'nnus-header-line-action-value)))
                         (rhs (concat u-g " " u-s))
                         (rhs-w (string-width rhs))
                         (lbl-raw (or (plist-get spec :sidebar-label)
                                      (plist-get spec :action-value)
                                      ""))
                         (lbl-face (or (plist-get spec :sidebar-face)
                                       'nnus-header-line-info-label))
                         (lbl-max (max 4 (- w 6 rhs-w)))
                         (lbl (nnus-render-fit-width
                               lbl-raw lbl-max ascii-p)))
                    (concat "  "
                            (propertize lbl 'face lbl-face)
                            (nnus-render-align-right-spacer (+ 2 rhs-w))
                            rhs))
                (let* ((inner (max 16 (- w 4)))
                       (act-lbl (or (plist-get spec :action-label) ""))
                       (act-val (or (plist-get spec :action-value) ""))
                       (act-face (or (plist-get spec :action-face)
                                     'nnus-header-line-action-value))
                       (show-act-lbl (and (> w 84)
                                          (not (string-empty-p
                                                act-lbl))))
                       (act-s
                        (concat
                         (if show-act-lbl
                             (propertize
                              (concat act-lbl " ")
                              'face 'nnus-header-line-action-label)
                           "")
                         (propertize act-val 'face act-face)))
                       (act-w (string-width act-s))
                       (stats-s (nnus-render--format-header-stats-spec
                                 spec w gstyle tbl))
                       (stats-w (string-width stats-s))
                       (extras-max
                        (min (floor (* 0.48 inner))
                             (max 0 (- inner act-w stats-w 14))))
                       (extra-s (nnus-render--format-header-extras
                                 (plist-get spec :extras)
                                 extras-max ascii-p
                                 (plist-get spec :standalone-p)))
                       (extra-w (string-width extra-s))
                       (rhs-s (if (string-empty-p extra-s)
                                  stats-s
                                (concat extra-s "   " stats-s)))
                       (rhs-w (if (string-empty-p extra-s)
                                  stats-w
                                (+ extra-w 3 stats-w)))
                       (lhs-gap (if (> act-w 0) 2 0))
                       (info-avail
                        (max 4 (- inner act-w lhs-gap rhs-w 2)))
                       (info-lbl (or (plist-get spec :info-label) ""))
                       (info-raw (or (plist-get spec :info-value) ""))
                       (use-info-lbl
                        (and (not (string-empty-p info-lbl))
                             (>= (- info-avail
                                    (1+ (string-width info-lbl)))
                                 10)))
                       (val-budget
                        (if use-info-lbl
                            (- info-avail
                               (1+ (string-width info-lbl)))
                          info-avail))
                       (has-space (string-match-p "[ \t]" info-raw))
                       (info-val
                        (cond
                         ((and (not has-space)
                               (string-match-p
                                "/\\|\\.mbox\\|\\.gz\\|https?://"
                                info-raw))
                          (nnus-render-truncate-middle
                           info-raw val-budget ascii-p))
                         ((and (not has-space)
                               (>= (length (split-string
                                            info-raw "\\." nil))
                                   3))
                          (nnus-render-abbreviate-group
                           info-raw val-budget ascii-p))
                         (t
                          (nnus-render-fit-width
                           info-raw val-budget ascii-p))))
                       (info-s
                        (concat
                         (if use-info-lbl
                             (propertize
                              (concat info-lbl " ")
                              'face 'nnus-header-line-info-label)
                           "")
                         (propertize
                          info-val 'face 'nnus-header-line-info-value)))
                       (lhs (concat "  "
                                    act-s
                                    (if (> lhs-gap 0) "  " "")
                                    info-s))
                       (rhs-off (+ 2 rhs-w)))
                  (concat lhs
                          (nnus-render-align-right-spacer rhs-off)
                          rhs-s)))))
        (setq nnus-render--header-zones-key mkey
              nnus-render--header-zones-val res)
        res))))

;;;; Smart Calendar-Year Dates, Authors, and Thread Guides

(defun nnus-render--year-for-day (day unix-secs)
  "Return cached local calendar year for DAY corresponding to UNIX-SECS."
  (or (gethash day nnus-render--year-cache)
      (puthash day
               (nth 5 (decode-time (seconds-to-time unix-secs)))
               nnus-render--year-cache)))

(defun nnus-render-format-date
    (unix-secs style &optional custom-format now-secs)
  "Format UNIX-SECS according to date display STYLE.
STYLE is one of `smart', `relative', `iso', or `custom'.
CUSTOM-FORMAT is used when STYLE is `custom'.  NOW-SECS defaults to
current wall time."
  (if (not (and (numberp unix-secs) (> unix-secs 0)))
      (if (eq style 'iso) "---- -- --" "     -")
    (let* ((ts (floor unix-secs))
           (now (floor (or now-secs (float-time))))
           (delta (- now ts)))
      (pcase style
        ('iso
         (let* ((day (/ ts 86400))
                (key (list 'iso day nil)))
           (or (gethash key nnus-render--date-cache)
               (puthash key
                        (format-time-string
                         "%Y-%m-%d" (seconds-to-time ts) t)
                        nnus-render--date-cache))))
        ('custom
         (let ((fmt (or custom-format "%Y-%m-%d")))
           (format-time-string fmt (seconds-to-time ts))))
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
         ;; `smart': today -> HH:MM, same year -> Mon DD, else ISO
         (let* ((today (/ now 86400))
                (day (/ ts 86400)))
           (cond
            ((and (= day today) (>= delta 0) (< delta 86400))
             (format-time-string "%H:%M" (seconds-to-time ts)))
            ((= (nnus-render--year-for-day day ts)
                (nnus-render--year-for-day today now))
             (let ((key (list 'smart-short day nil)))
               (or (gethash key nnus-render--date-cache)
                   (puthash key
                            (format-time-string
                             "%b %d" (seconds-to-time ts))
                            nnus-render--date-cache))))
            (t
             (let ((key (list 'iso day nil)))
               (or (gethash key nnus-render--date-cache)
                   (puthash key
                            (format-time-string
                             "%Y-%m-%d"
                             (seconds-to-time ts) t)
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

(defun nnus-render--format-guide-prefix (guide eff)
  "Transform daemon 2-col GUIDE into aligned prefix for EFF style.
`unicode' and `ascii' expand each 2-col ancestor step (`│ ' or `  ')
to 3 columns so child branches align directly beneath their parent's
author after the 3-col branch plus space (`├─ ' or `+- ').  `compact'
keeps 2-col ancestor steps paired with 1-col branches (`├' or `└')."
  (let ((len (length guide)))
    (if (< len 2)
        guide
      (let* ((tail (substring guide (- len 2)))
             (branch-p (or (equal tail "├─") (equal tail "└─")))
             (head (if branch-p (substring guide 0 (- len 2)) guide))
             (parts nil)
             (i 0)
             (hlen (length head)))
        (while (< i hlen)
          (let ((chunk (if (<= (+ i 2) hlen)
                           (substring head i (+ i 2))
                         (substring head i))))
            (push
             (pcase eff
               ('ascii
                (cond
                 ((equal chunk "│ ") "|  ")
                 ((equal chunk "  ") "   ")
                 (t (replace-regexp-in-string "│" "|" chunk t t))))
               ('compact chunk)
               (_
                (cond
                 ((equal chunk "│ ") "│  ")
                 ((equal chunk "  ") "   ")
                 (t chunk))))
             parts)
            (setq i (+ i (length chunk)))))
        (when branch-p
          (push
           (pcase eff
             ('ascii (if (equal tail "├─") "+-" "`-"))
             ('compact (if (equal tail "├─") "├" "└"))
             (_ tail))
           parts))
        (apply #'concat (nreverse parts))))))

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
         (styled (nnus-render--format-guide-prefix g eff)))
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

(defun nnus-render--blend-face-bg (target-face fg-face bg-rgb ratio)
  "Blend FG-FACE foreground into BG-RGB by RATIO for TARGET-FACE."
  (let* ((fg (face-foreground fg-face nil t))
         (fg-rgb (and (stringp fg) (color-name-to-rgb fg))))
    (if fg-rgb
        (let* ((mixed (color-blend fg-rgb bg-rgb ratio))
               (hex (apply #'color-rgb-to-hex (append mixed '(2)))))
          (set-face-attribute target-face nil :background hex)
          t)
      (set-face-attribute target-face nil :background 'unspecified)
      nil)))

(defun nnus-render-refresh-surface-tint (&rest _args)
  "Update GUI card, row, and banner surface tints from active theme.
Uses Emacs built-in `color-blend' on graphic frames when
`nnus-ui-surface-tint' is non-nil; resets backgrounds to
`unspecified' on TTY or when surface tinting is disabled."
  (let ((tinted nil)
        (specs '((nnus-surface-card default 0.07)
                 (nnus-summary-current default 0.08)
                 (nnus-summary-active font-lock-keyword-face 0.05)
                 (nnus-summary-undated warning 0.06)
                 (nnus-group-current default 0.08)
                 (nnus-group-active font-lock-keyword-face 0.05)
                 (nnus-topic-heading default 0.055)
                 (nnus-article-header-card default 0.055)
                 (nnus-article-code-block default 0.045)
                 (nnus-article-html-bar default 0.065)
                 (nnus-ui-banner-info font-lock-type-face 0.09)
                 (nnus-ui-banner-positive success 0.09)
                 (nnus-ui-banner-warning warning 0.10)
                 (nnus-ui-banner-error error 0.10))))
    (when (and nnus-ui-surface-tint
               (display-graphic-p)
               (fboundp 'color-blend))
      (let* ((bg (face-background 'default nil t))
             (bg-rgb (and (stringp bg) (color-name-to-rgb bg))))
        (when bg-rgb
          (dolist (sp specs)
            (when (nnus-render--blend-face-bg
                   (nth 0 sp) (nth 1 sp) bg-rgb (nth 2 sp))
              (setq tinted t))))))
    (unless tinted
      (dolist (sp specs)
        (set-face-attribute (nth 0 sp) nil :background 'unspecified))
      ;; Keep GUI focus highlights background-only when tinting is off.
      (when (display-graphic-p)
        (let ((hl-bg (face-background 'highlight nil t)))
          (when (and (stringp hl-bg)
                     (not (string-prefix-p "unspecified" hl-bg)))
            (set-face-attribute
             'nnus-summary-current nil :background hl-bg)
            (set-face-attribute
             'nnus-group-current nil :background hl-bg)))))
    (nnus-render-clear-caches)
    tinted))

(defun nnus-render-activate-theme-sync ()
  "Install theme-change synchronization for nnus UI caches once."
  (unless nnus-render--theme-hook-installed
    (setq nnus-render--theme-hook-installed t)
    (when (boundp 'enable-theme-functions)
      (add-hook 'enable-theme-functions
                #'nnus-render-refresh-surface-tint))
    (when (boundp 'disable-theme-functions)
      (add-hook 'disable-theme-functions
                #'nnus-render-refresh-surface-tint)))
  (nnus-render-refresh-surface-tint))

(provide 'nnus-render)
;;; nnus-render.el ends here
