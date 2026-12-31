;;; nnus-render-glyphs.el --- Pre-cached glyphs and badges -*- lexical-binding: t; -*-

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

;; Zero-hard-dependency glyph tables, pre-cached alignment spacers,
;; `2ch' slot cells, optional soft `nerd-icons' `:family' extraction,
;; and O(1) 16-state `article.mime_class' badge lookup shared across
;; all nnus views.
;;
;; All hot-path lookup helpers read from pre-populated hash tables
;; and vectors without calling `string-pixel-width' or invoking
;; external icon constructors during scrolling.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-util)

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

(defvar nnus-render-glyphs--spacer-cache
  (make-hash-table :test 'equal)
  "Cache mapping column numbers to `(space :align-to COL)' spacers.")

(defvar nnus-render-glyphs--right-spacer-cache
  (make-hash-table :test 'equal)
  "Cache mapping offsets to `(- right OFFSET)' alignment spacers.")

(defvar nnus-render-glyphs--slot-cell-cache
  (make-hash-table :test 'equal)
  "Cache mapping `(STYLE KEY FACE)' to pre-formatted `2ch' cells.")

(defvar nnus-render-glyphs--nerd-families
  (make-hash-table :test 'eq)
  "Map from glyph symbol keys to extracted Nerd Font `:family' names.")

(defvar nnus-render-glyphs--unicode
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

(defvar nnus-render-glyphs--ascii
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

(defvar nnus-render-glyphs--nerd-specs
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

(defvar nnus-render-glyphs--tables (make-hash-table :test 'eq)
  "Pre-cached hash tables keyed by resolved style symbol.")

(defvar nnus-render-glyphs--mime-badge-cache
  (make-hash-table :test 'eq)
  "Pre-cached 16-entry `mime_class' badge vectors per glyph style.")

;;;; Glyph, Spacer, and MIME Badge Lookup

(defun nnus-render-glyphs-clear-caches ()
  "Clear pre-cached glyph, slot, badge, and spacer tables."
  (clrhash nnus-render-glyphs--tables)
  (clrhash nnus-render-glyphs--nerd-families)
  (clrhash nnus-render-glyphs--slot-cell-cache)
  (clrhash nnus-render-glyphs--mime-badge-cache)
  (clrhash nnus-render-glyphs--spacer-cache)
  (clrhash nnus-render-glyphs--right-spacer-cache))

(defun nnus-render-glyphs--nerd-icons-p ()
  "Return non-nil when optional `nerd-icons' library is available."
  (require 'nerd-icons nil t))

(defun nnus-render-effective-glyph-style (&optional frame)
  "Return the resolved glyph style symbol for FRAME.
Returns one of `unicode', `ascii', or `nerd-icons'."
  (let ((graphic (display-graphic-p frame)))
    (pcase nnus-ui-glyph-style
      ('ascii 'ascii)
      ('unicode 'unicode)
      ('nerd-icons
       (if (and graphic (nnus-render-glyphs--nerd-icons-p))
           'nerd-icons
         (if graphic 'unicode 'ascii)))
      (_ (if graphic 'unicode 'ascii)))))

(defun nnus-render-glyphs--extract-family (face-prop)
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

(defun nnus-render-glyphs--resolve-nerd (spec)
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
                   (fam (nnus-render-glyphs--extract-family fprop)))
              (when (stringp fam)
                (puthash key fam nnus-render-glyphs--nerd-families))
              (copy-sequence s))))
      (error nil))))

(defun nnus-render-glyphs--build-table (style)
  "Construct a fast hash table of glyph strings for resolved STYLE."
  (let ((tbl (make-hash-table :test 'eq :size 80))
        (base (if (eq style 'ascii)
                  nnus-render-glyphs--ascii
                nnus-render-glyphs--unicode)))
    (dolist (pair base)
      (puthash (car pair) (cdr pair) tbl))
    (when (and (eq style 'nerd-icons)
               (nnus-render-glyphs--nerd-icons-p))
      (dolist (spec nnus-render-glyphs--nerd-specs)
        (let ((g (nnus-render-glyphs--resolve-nerd spec)))
          (when g
            (puthash (car spec) g tbl)))))
    tbl))

(defun nnus-render-glyph-table (&optional style frame)
  "Return the pre-cached glyph hash table for STYLE on FRAME."
  (let ((eff (or style (nnus-render-effective-glyph-style frame))))
    (or (gethash eff nnus-render-glyphs--tables)
        (puthash eff (nnus-render-glyphs--build-table eff)
                 nnus-render-glyphs--tables))))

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
          (let ((fam (gethash key nnus-render-glyphs--nerd-families)))
            (if (stringp fam)
                (list face (list :family fam))
              face)))
      face)))

(defun nnus-render-visual-width (text &optional gstyle)
  "Return conservative display column width of TEXT under GSTYLE.
Pure ASCII strings take an O(1) C path via `string-width'.  On
non-ASCII graphic styles, adds 1 cell for narrow-reported PUA and
symbol codepoints that commonly render at 1.4-2.1ch in GUI fonts."
  (let ((s (if (stringp text) text "")))
    (if (or (eq gstyle 'ascii)
            (= (length s) (string-bytes s)))
        (string-width s)
      (let ((w (string-width s))
            (n (length s))
            (i 0))
        (while (< i n)
          (let ((ch (aref s i)))
            (when (and (> ch #x7f)
                       (= (char-width ch) 1)
                       (or (and (>= ch #x2190) (<= ch #x21ff))
                           (= ch #x229e)
                           (and (>= ch #x2300) (<= ch #x23ff))
                           (and (>= ch #x2600) (<= ch #x27bf))
                           (and (>= ch #x2b00) (<= ch #x2bff))
                           (and (>= ch #xe000) (<= ch #xf8ff))
                           (>= ch #xf0000)))
              (setq w (1+ w))))
          (setq i (1+ i)))
        w))))

(defun nnus-render-glyph-cells (key &optional style frame)
  "Return conservative display cell width (`0', `1', or `2') for KEY.
STYLE and FRAME select the resolved glyph preset.  Never calls
`string-pixel-width': ASCII glyphs use exact `string-width', Nerd
Font PUA glyphs reserve 2 cells, and Unicode glyphs delegate to
`nnus-render-visual-width' so right-aligned rows never overflow."
  (let* ((eff (or style (nnus-render-effective-glyph-style frame)))
         (tbl (nnus-render-glyph-table eff frame))
         (g (nnus-render-glyph key tbl)))
    (cond
     ((or (not (stringp g)) (string-empty-p g)) 0)
     ((eq eff 'ascii) (string-width g))
     ((eq eff 'nerd-icons) (max 2 (string-width g)))
     (t (nnus-render-visual-width g eff)))))

(defun nnus-render-slot-cell (key face &optional style frame)
  "Return a pre-cached `2ch' cell string for KEY styled with FACE.
STYLE and FRAME select the resolved glyph preset.  Composes any Nerd
Font `:family' with FACE and never calls `string-pixel-width'."
  (let* ((eff (or style (nnus-render-effective-glyph-style frame)))
         (ckey (list eff key face)))
    (or (gethash ckey nnus-render-glyphs--slot-cell-cache)
        (let* ((tbl (nnus-render-glyph-table eff frame))
               (g (nnus-render-glyph key tbl))
               (cface (nnus-render-glyph-face face key eff frame))
               (txt (if (string-empty-p g)
                        "  "
                      (concat (propertize g 'face cface) " "))))
          (puthash ckey txt nnus-render-glyphs--slot-cell-cache)))))

(defun nnus-render-align-spacer (col)
  "Return a cached single-space string aligned to display column COL."
  (let ((c (if (numberp col) (max 0 col) 0)))
    (or (gethash c nnus-render-glyphs--spacer-cache)
        (puthash c
                 (propertize " " 'display (list 'space :align-to c))
                 nnus-render-glyphs--spacer-cache))))

(defun nnus-render-align-right-spacer (offset)
  "Return a cached space aligned OFFSET columns left of right edge."
  (let ((off (if (numberp offset) (max 0 offset) 0)))
    (or (gethash off nnus-render-glyphs--right-spacer-cache)
        (puthash
         off
         (propertize
          " " 'display (list 'space :align-to (list '- 'right off)))
         nnus-render-glyphs--right-spacer-cache))))

;;;; Pre-Cached 16-State `article.mime_class' Badges

(defun nnus-render-glyphs--build-mime-vec (style)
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
         (vec (or (gethash eff nnus-render-glyphs--mime-badge-cache)
                  (puthash eff
                           (nnus-render-glyphs--build-mime-vec eff)
                           nnus-render-glyphs--mime-badge-cache))))
    (aref vec idx)))

(provide 'nnus-render-glyphs)
;;; nnus-render-glyphs.el ends here
