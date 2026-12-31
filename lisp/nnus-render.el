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

;; Shared modern UI rendering primitives for all nnus views:
;;
;; - Re-exports `nnus-render-glyphs' (pre-cached tri-mode glyph tables,
;;   alignment spacers, `2ch' slot cells, and O(1) MIME badges).
;; - Shared propertized chunk builders, segment builders, face
;;   composition, GUI padding lines, soft-wrapped banner emitters, and
;;   empty-state notice emitters reused across Group, Summary, and
;;   Article formatters.
;; - Fast prose soft wrapping (`nnus-render-wrap-text'), width-safe
;;   truncation, sticky four-zone and memoized two-zone header-lines,
;;   smart calendar-year dates, author/group/label/byte formatters,
;;   declarative column width resolution, and theme-derived GUI surface
;;   tinting via Emacs built-in `color-blend'.
;;
;; All hot-path helpers strictly avoid `string-pixel-width' and
;; dynamic icon generation so 70-row Summary scrolling remains well
;; under the 16 ms frame budget.

;;; Code:

(require 'cl-lib)
(require 'color)
(require 'nnus-faces)
(require 'nnus-render-glyphs)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

;;;; Internal Caches and Reusable Scratch State

(defvar nnus-render--header-zones-key nil
  "Last cache key for memoized `nnus-render-header-line-zones'.")

(defvar nnus-render--header-zones-val nil
  "Last cached header-line string from `nnus-render-header-line-zones'.")

(defvar nnus-render--wrap-scratch nil
  "Reusable hidden scratch buffer for `nnus-render-wrap-text'.")

(defvar nnus-render--date-cache (make-hash-table :test 'equal)
  "Pre-cached formatted date strings keyed by `(STYLE DAY FORMAT)'.")

(defvar nnus-render--year-cache (make-hash-table :test 'eql)
  "Pre-cached calendar year keyed by UTC day number.")

(defvar nnus-render--theme-hook-installed nil
  "Non-nil once `nnus-render-refresh-surface-tint' is on theme hooks.")

(defun nnus-render-clear-caches ()
  "Clear pre-cached glyph, slot, badge, date, spacer, and header maps."
  (nnus-render-glyphs-clear-caches)
  (clrhash nnus-render--date-cache)
  (clrhash nnus-render--year-cache)
  (setq nnus-render--header-zones-key nil
        nnus-render--header-zones-val nil))

;;;; Shared Builders, Face Composition, Padding, and Banners

(defun nnus-render-compose-face (fg bg)
  "Combine foreground face FG with optional surface face BG."
  (cond
   ((null bg) (or fg 'default))
   ((null fg) bg)
   ((listp fg) (append fg (list bg)))
   (t (list fg bg))))

(defun nnus-render-sanitize-line (str)
  "Normalize control characters in STR to single spaces and trim."
  (if (and (stringp str)
           (string-match-p "[\000-\037\177]" str))
      (string-trim
       (replace-regexp-in-string "[\000-\037\177]+" " " str))
    (if (stringp str) (string-trim str) "")))

(defun nnus-render-make-builder ()
  "Return mutable `(CHUNKS . OFFSET)' propertized-string builder."
  (cons nil 0))

(defun nnus-render-emit (b str &optional props)
  "Append STR with optional text PROPS to chunk builder B."
  (when (> (length str) 0)
    (let ((chunk (if props
                     (apply #'propertize str props)
                   str)))
      (push chunk (car b))
      (setcdr b (+ (cdr b) (length str))))))

(defun nnus-render-emit-spacer (b spacer-str props)
  "Append aligned SPACER-STR to chunk builder B with PROPS."
  (let ((disp (get-text-property 0 'display spacer-str)))
    (nnus-render-emit b " " (append (list 'display disp) props))))

(defun nnus-render-build (b)
  "Finalize chunk builder B into a single concatenated string."
  (if (car b) (apply #'concat (nreverse (car b))) ""))

(defun nnus-render-make-seg-builder ()
  "Return mutable `(PARTS SEGS OFFSET)' segment-span builder."
  (list nil nil 0))

(defun nnus-render-seg-emit (b str props)
  "Append STR with deferred text PROPS to segment builder B."
  (when (> (length str) 0)
    (let* ((pos (nth 2 b))
           (end (+ pos (length str))))
      (push str (nth 0 b))
      (push (list pos end props) (nth 1 b))
      (setf (nth 2 b) end))))

(defun nnus-render-seg-emit-spacer (b spacer-str props)
  "Append aligned SPACER-STR to segment builder B with PROPS."
  (let* ((disp (get-text-property 0 'display spacer-str))
         (full (append (list 'display disp) props)))
    (nnus-render-seg-emit b " " full)))

(defun nnus-render-seg-build (b)
  "Materialize segment builder B into a single propertized string."
  (let ((str (apply #'concat (nreverse (nth 0 b)))))
    (dolist (seg (nth 1 b))
      (let ((sb (nth 0 seg))
            (se (nth 1 seg)))
        (when (< sb se)
          (set-text-properties sb se (nth 2 seg) str))))
    str))

(defun nnus-render-pad-line (height graphic-p)
  "Return a GUI vertical separator line of HEIGHT, or empty on TTY.
When GRAPHIC-P is nil or HEIGHT is non-positive, returns empty string
so terminals preserve a strict integer line grid."
  (if (and graphic-p (numberp height) (> height 0))
      (propertize "\n"
                  'face (list :height height)
                  'read-only t
                  'front-sticky t)
    ""))

(defun nnus-render-emit-pad-line (emit-fn b height)
  "Emit a standalone GUI vertical separator line via EMIT-FN into B.
HEIGHT is applied via face `:height' so sub-line spacing renders
accurately on graphic frames."
  (when (and (numberp height) (> height 0))
    (funcall emit-fn
             b "\n" (list 'face (list :height height)
                          'read-only t 'front-sticky t))))

(defun nnus-render-emit-banners (emit-fn b banners width)
  "Emit soft-wrapped BANNERS via EMIT-FN into builder B within WIDTH.
Each item of BANNERS is `(KIND . TEXT)' where KIND is `error' or
`warning'.  Returns the number of rendered visual banner lines."
  (let ((lines-out 0)
        (inner (max 4 (- width 4))))
    (dolist (bn banners)
      (let* ((kind (car bn))
             (txt (cdr bn))
             (face (if (eq kind 'error)
                       'nnus-ui-banner-error
                     'nnus-ui-banner-warning))
             (wrapped (split-string
                       (nnus-render-wrap-text txt inner) "\n")))
        (dolist (line wrapped)
          (let ((pad (max 0 (- inner (nnus-render-visual-width line)))))
            (funcall emit-fn
                     b " " '(face default read-only t front-sticky t))
            (funcall emit-fn
                     b (concat " " line (make-string (1+ pad) ?\s))
                     (list 'face face 'read-only t 'front-sticky t))
            (funcall emit-fn
                     b "\n" '(read-only t front-sticky t))
            (setq lines-out (1+ lines-out))))))
    lines-out))

(defun nnus-render-emit-empty-notice
    (emit-fn spacer-fn b notice width &optional fallback text-face hint-face)
  "Emit soft-wrapped empty-state NOTICE `(TEXT . HINT)' into B.
EMIT-FN appends chunks and SPACER-FN appends aligned spacers into B
within WIDTH columns.  FALLBACK provides default text; TEXT-FACE and
HINT-FACE override the default muted and info faces."
  (let* ((inner (max 4 (- width 3)))
         (text (or (car notice) fallback "(empty)"))
         (hint (cdr notice))
         (tface (or text-face 'nnus-ui-muted))
         (hface (or hint-face 'nnus-ui-info))
         (wrapped (split-string
                   (nnus-render-wrap-text text inner) "\n"))
         (last-idx (1- (length wrapped)))
         (i 0))
    (dolist (line wrapped)
      (let* ((lw (nnus-render-visual-width line))
             (hw (if (and (stringp hint) (not (string-empty-p hint)))
                     (nnus-render-visual-width hint)
                   0))
             (can-hint (and (= i last-idx)
                            (> hw 0)
                            (<= (+ lw 2 hw) inner))))
        (funcall emit-fn
                 b "  " '(face default read-only t front-sticky t))
        (funcall emit-fn
                 b line (list 'face tface 'read-only t 'front-sticky t))
        (when can-hint
          (funcall spacer-fn
                   b (nnus-render-align-right-spacer (+ 2 hw))
                   '(face default read-only t front-sticky t))
          (funcall emit-fn
                   b hint (list 'face hface 'read-only t 'front-sticky t)))
        (funcall emit-fn b "\n" '(read-only t front-sticky t))
        (when (and (= i last-idx) (not can-hint) (> hw 0))
          (dolist (hl (split-string
                       (nnus-render-wrap-text hint inner) "\n"))
            (funcall emit-fn
                     b "  " '(face default read-only t front-sticky t))
            (funcall emit-fn
                     b hl (list 'face hface 'read-only t 'front-sticky t))
            (funcall emit-fn b "\n" '(read-only t front-sticky t)))))
      (setq i (1+ i)))))

;;;; Fast Prose Soft Wrapping and Width-Safe Truncation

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
  (let ((col (max 4 (or width 72)))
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

;;;; Shared Pure Formatting Helpers (Zero Pixel Width)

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

;;;; Sticky Four-Zone `header-line-format' (General Views)

(defun nnus-render-header-line
    (action info extra stats &optional width)
  "Format a four-zone sticky header-line string within WIDTH columns.
Zones are ACTION (leading view badge), INFO (primary context),
EXTRA (secondary filter/sync status), and STATS (right-aligned
counts).  Truncates EXTRA then INFO on narrow 72/80-column windows
without calling `string-pixel-width'."
  (let* ((w (max 8 (or width (window-body-width) 80)))
         (act-s (if (and (stringp action) (not (string-empty-p action)))
                    (concat " " action)
                  ""))
         (info-raw (if (stringp info) info ""))
         (extra-raw (if (stringp extra) extra ""))
         (stats-s (if (and (stringp stats) (not (string-empty-p stats)))
                      (concat stats " ")
                    ""))
         (act-w (nnus-render-visual-width act-s))
         (stats-w (nnus-render-visual-width stats-s))
         (avail (max 1 (- w act-w stats-w 3)))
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
    (let ((lhs-parts nil))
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

(defun nnus-render--format-header-sidebar (spec w gstyle tbl ascii-p)
  "Format compact narrow-sidebar header-line from SPEC within W cols.
GSTYLE, TBL, and ASCII-P control glyph selection and truncation."
  (let* ((unread (or (plist-get spec :unread) 0))
         (u-g (propertize
               (nnus-render-glyph 'unread tbl)
               'face (nnus-render-glyph-face
                      'nnus-header-line-unread 'unread gstyle)))
         (u-s (propertize
               (nnus-render-compact-count unread)
               'face (if (> unread 0)
                         'nnus-header-line-unread
                       'nnus-header-line-action-value)))
         (rhs (concat u-g " " u-s))
         (rhs-w (nnus-render-visual-width rhs gstyle))
         (lbl-raw (or (plist-get spec :sidebar-label)
                      (plist-get spec :action-value)
                      ""))
         (lbl-face (or (plist-get spec :sidebar-face)
                       'nnus-header-line-info-label))
         (lbl (nnus-render-fit-width
               lbl-raw (max 1 (- w 6 rhs-w)) ascii-p)))
    (concat "  "
            (propertize lbl 'face lbl-face)
            (nnus-render-align-right-spacer (+ 2 rhs-w))
            rhs)))

(defun nnus-render--format-header-info-val (info-raw budget ascii-p)
  "Fit header INFO-RAW string into BUDGET columns honoring ASCII-P."
  (let ((has-space (string-match-p "[ \t]" info-raw)))
    (cond
     ((and (not has-space)
           (string-match-p "/\\|\\.mbox\\|\\.gz\\|https?://" info-raw))
      (nnus-render-truncate-middle info-raw budget ascii-p))
     ((and (not has-space)
           (>= (length (split-string info-raw "\\." nil)) 3))
      (nnus-render-abbreviate-group info-raw budget ascii-p))
     (t (nnus-render-fit-width info-raw budget ascii-p)))))

(defun nnus-render--format-header-full (spec w gstyle tbl ascii-p)
  "Format standard two-zone header-line from SPEC within W columns.
GSTYLE, TBL, and ASCII-P control glyphs and width-safe truncation."
  (let* ((inner (max 6 (- w 4)))
         (act-lbl (or (plist-get spec :action-label) ""))
         (act-val (or (plist-get spec :action-value) ""))
         (act-face (or (plist-get spec :action-face)
                       'nnus-header-line-action-value))
         (show-act-lbl (and (> w 84) (not (string-empty-p act-lbl))))
         (act-s (concat
                 (if show-act-lbl
                     (propertize (concat act-lbl " ")
                                 'face 'nnus-header-line-action-label)
                   "")
                 (propertize act-val 'face act-face)))
         (act-w (nnus-render-visual-width act-s gstyle))
         (stats-s (nnus-render--format-header-stats-spec
                   spec w gstyle tbl))
         (stats-w (nnus-render-visual-width stats-s gstyle))
         (extras-max (min (floor (* 0.48 inner))
                          (max 0 (- inner act-w stats-w 14))))
         (extra-s (nnus-render--format-header-extras
                   (plist-get spec :extras) extras-max ascii-p
                   (plist-get spec :standalone-p)))
         (extra-w (nnus-render-visual-width extra-s gstyle))
         (rhs-s (if (string-empty-p extra-s)
                    stats-s
                  (concat extra-s "   " stats-s)))
         (rhs-w (if (string-empty-p extra-s)
                    stats-w
                  (+ extra-w 3 stats-w)))
         (lhs-gap (if (> act-w 0) 2 0))
         (info-avail (max 1 (- inner act-w lhs-gap rhs-w 2)))
         (info-lbl (or (plist-get spec :info-label) ""))
         (info-raw (or (plist-get spec :info-value) ""))
         (use-lbl (and (not (string-empty-p info-lbl))
                       (>= (- info-avail (1+ (string-width info-lbl)))
                           10)))
         (val-budget (if use-lbl
                         (- info-avail (1+ (string-width info-lbl)))
                       info-avail))
         (info-val (nnus-render--format-header-info-val
                    info-raw val-budget ascii-p))
         (info-s (concat
                  (if use-lbl
                      (propertize (concat info-lbl " ")
                                  'face 'nnus-header-line-info-label)
                    "")
                  (propertize info-val
                              'face 'nnus-header-line-info-value)))
         (lhs (concat "  " act-s (if (> lhs-gap 0) "  " "") info-s)))
    (concat lhs
            (nnus-render-align-right-spacer (+ 2 rhs-w))
            rhs-s)))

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
  (let* ((w (max 8 (or width (window-body-width) 80)))
         (gstyle (or (plist-get spec :style)
                     (nnus-render-effective-glyph-style)))
         (mkey (list w gstyle spec)))
    (if (equal mkey nnus-render--header-zones-key)
        nnus-render--header-zones-val
      (let* ((ascii-p (eq gstyle 'ascii))
             (tbl (nnus-render-glyph-table gstyle))
             (sb-thresh (plist-get spec :sidebar-threshold))
             (res (if (and (integerp sb-thresh) (<= w sb-thresh))
                      (nnus-render--format-header-sidebar
                       spec w gstyle tbl ascii-p)
                    (nnus-render--format-header-full
                     spec w gstyle tbl ascii-p))))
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
