;;; nnus-summary-format.el --- Pure Summary layout engine for nnus -*- lexical-binding: t; -*-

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

;; Pure functional formatting and geometry engine for `*nnus-summary*'.
;;
;; Implements the three Summary layouts (`thread' heading plus member
;; rows, `two-line' flat cards, and `single-line' compact rows), the
;; orthogonal 4+6 status and content icon slot grammar (defaulting to
;; compact right-hugging slots on a `2ch' grid), deep thread-tree
;; compression, author-first changed-subject budgeting, CJK-safe width
;; truncation, soft-wrapped status banners, and structured two-zone
;; header-line specification assembly.
;;
;; Keeps zero buffer-state mutation, zero cross-file `--' accesses,
;; zero circular dependencies, and zero `string-pixel-width' calls on
;; the rendering hot path.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-render)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

;;;; Row Extractors and Origin Formatting

(defsubst nnus-summary-format--row-bytes (row)
  "Return optional byte size column (index 10) from ROW, or 0."
  (if (> (length row) 10) (or (aref row 10) 0) 0))

(defsubst nnus-summary-format--row-xflags (row)
  "Return optional extended flag bitmask (index 11) from ROW, or 0."
  (if (> (length row) 11) (or (aref row 11) 0) 0))

(defsubst nnus-summary-format--vec-at (vec idx)
  "Return element IDX of VEC when in bounds, or nil."
  (and (vectorp vec) (>= idx 0) (< idx (length vec)) (aref vec idx)))

(defun nnus-summary-format--addr-match-p (text matcher)
  "Return non-nil when TEXT matches user address MATCHER."
  (when (and (stringp text) (not (string-empty-p text)) matcher)
    (let ((case-fold-search t))
      (cond
       ((stringp matcher)
        (string-match-p matcher text))
       ((listp matcher)
        (let ((hit nil))
          (dolist (addr matcher hit)
            (when (and (not hit) (stringp addr)
                       (not (string-empty-p addr))
                       (string-search (downcase addr)
                                      (downcase text)))
              (setq hit t)))))))))

(defun nnus-summary-format--format-micro-badge
    (text max-w ascii-p)
  "Truncate bracketed micro-badge TEXT to MAX-W, keeping closing `]'.
When ASCII-P is non-nil, uses `~]' instead of `…]'."
  (let ((w (string-width text)))
    (if (<= w max-w)
        text
      (let* ((ell (if ascii-p "~]" "…]"))
             (keep (max 2 (- max-w (string-width ell)))))
        (concat (truncate-string-to-width text keep) ell)))))

(defun nnus-summary-format--format-origin (raw max-w ascii-p)
  "Format origin group, path, or URL RAW within MAX-W columns.
ASCII-P selects ASCII ellipses when truncating."
  (let ((clean (nnus-render-sanitize-line raw)))
    (cond
     ((string-empty-p clean) "")
     ((string-match-p "/\\|\\.mbox\\|\\.gz\\|https?://" clean)
      (nnus-render-truncate-middle clean max-w ascii-p))
     ((>= (length (split-string clean "\\." nil)) 3)
      (nnus-render-abbreviate-group clean max-w ascii-p))
     (t (nnus-render-fit-width clean max-w ascii-p)))))

;;;; Orthogonal 4+6 Status & Content Slot Resolution

(defun nnus-summary-format--status-slots (row server-kind)
  "Return 4-element vector `[S1 S2 S3 S4]' of `(KEY . FACE)' or nil.
ROW is a positional Summary row; SERVER-KIND is the backend string."
  (let* ((mflags (aref row 3))
         (score (or (aref row 8) 0))
         (xflags (nnus-summary-format--row-xflags row))
         (sparse (/= (logand mflags nnus-mflag-sparse) 0))
         (local-disk (member server-kind '("maildir" "feed" "local")))
         (s1
          (cond
           ((/= (logand mflags nnus-mflag-processable) 0)
            '(process . nnus-ui-attention))
           ((> score 0) '(score-high . nnus-ui-attention))
           ((< score 0) '(score-low . nnus-ui-muted))
           (t nil)))
         (s2
          (cond
           ((/= (logand xflags nnus-xflag-sync-failed) 0)
            '(sync-failed . nnus-summary-badge-error))
           ((/= (logand xflags nnus-xflag-sync-pending) 0)
            '(sync-pending . nnus-ui-warning))
           ((/= (logand xflags
                        (logior nnus-xflag-remote-absent
                                nnus-xflag-server-gone))
                0)
            '(remote-absent . nnus-summary-badge-error))
           ((/= (logand mflags nnus-mflag-persistent) 0)
            '(persistent . nnus-ui-positive))
           ((/= (logand mflags nnus-mflag-downloadable) 0)
            '(downloadable . nnus-ui-info))
           ((and (not local-disk)
                 (not sparse)
                 (= (logand mflags nnus-mflag-fetched) 0))
            '(undownloaded . nnus-ui-muted))
           (t nil)))
         (rep (/= (logand mflags nnus-mflag-replied) 0))
         (fwd (/= (logand mflags nnus-mflag-forwarded) 0))
         (s3
          (cond
           ((and rep fwd) '(replied-forwarded . nnus-ui-info))
           (rep '(replied . nnus-ui-positive))
           (fwd '(forwarded . nnus-ui-info))
           ((/= (logand mflags nnus-mflag-saved) 0)
            '(saved . nnus-ui-positive))
           (t nil)))
         (unread (/= (logand mflags nnus-mflag-unread) 0))
         (s4
          (cond
           (sparse '(sparse . nnus-ui-muted))
           ((/= (logand mflags nnus-mflag-ticked) 0)
            '(ticked . nnus-summary-ticked))
           ((/= (logand mflags nnus-mflag-dormant) 0)
            '(dormant . nnus-ui-muted))
           ((/= (logand mflags nnus-mflag-expirable) 0)
            '(expirable . nnus-ui-warning))
           ((/= (logand mflags nnus-mflag-killed) 0)
            '(killed . nnus-summary-killed))
           ((and unread (/= (logand mflags nnus-mflag-unseen) 0))
            '(unseen . nnus-ui-accent))
           (unread '(unread . nnus-ui-accent))
           (t '(read . nnus-ui-muted)))))
    (vector s1 s2 s3 s4)))

(defun nnus-summary-format--content-slots (row rev-info gstyle)
  "Return `(PAIRS . MICRO-BADGE)' for inline content slots of ROW.
REV-INFO is optional `[COUNT UNSEEN]' revision metadata; GSTYLE is
the resolved glyph style."
  (let* ((mclass (if (> (length row) 9) (or (aref row 9) 0) 0))
         (xflags (nnus-summary-format--row-xflags row))
         (pairs nil)
         (badge nil))
    (when (/= (logand mclass nnus-mime-class-attachment) 0)
      (push '(attachment . nnus-summary-badge-attachment) pairs))
    (when (/= (logand mclass nnus-mime-class-patch) 0)
      (push '(patch . nnus-summary-badge-patch) pairs))
    (when (/= (logand mclass nnus-mime-class-signed) 0)
      (push '(signed . nnus-summary-badge-signed) pairs))
    (when (/= (logand mclass nnus-mime-class-encrypted) 0)
      (push '(encrypted . nnus-summary-badge-encrypted) pairs))
    (when (or (/= (logand xflags nnus-xflag-has-revisions) 0)
              (and (vectorp rev-info) (> (aref rev-info 0) 0)))
      (push '(revision . nnus-ui-attention) pairs)
      (when (and (vectorp rev-info) (> (aref rev-info 0) 0))
        (let ((ver (aref rev-info 0))
              (unseen (and (> (length rev-info) 1)
                           (> (aref rev-info 1) 0))))
          (setq badge (cons (format "[v%d%s]" ver (if unseen "*" ""))
                            (if unseen
                                'nnus-ui-attention
                              'nnus-ui-muted))))))
    (ignore gstyle)
    (cons (nreverse pairs) badge)))

(defun nnus-summary-format--subject-face (mflags score)
  "Return semantic subject face for MFLAGS and SCORE."
  (cond
   ((/= (logand mflags nnus-mflag-sparse) 0) 'nnus-summary-sparse)
   ((/= (logand mflags nnus-mflag-killed) 0) 'nnus-summary-killed)
   ((/= (logand mflags nnus-mflag-expirable) 0)
    'nnus-summary-expirable)
   ((/= (logand mflags nnus-mflag-ticked) 0) 'nnus-summary-ticked)
   ((/= (logand mflags nnus-mflag-dormant) 0) 'nnus-summary-dormant)
   ((/= (logand mflags nnus-mflag-unread) 0)
    (cond
     ((> (or score 0) 0) 'nnus-summary-high-unread)
     ((< (or score 0) 0) 'nnus-summary-low-unread)
     (t 'nnus-summary-unread)))
   (t 'nnus-summary-read)))

(defun nnus-summary-format--author-face (mflags)
  "Return semantic author face for MFLAGS."
  (cond
   ((/= (logand mflags nnus-mflag-ticked) 0)
    'nnus-summary-author-ticked)
   ((/= (logand mflags nnus-mflag-unread) 0)
    'nnus-summary-author-unread)
   (t 'nnus-summary-author-read)))

;;;; Thread Metadata & Leading Column Geometry

(defun nnus-summary-format--fallback-thread-meta (rows idx)
  "Compute `[UNREAD TOTAL HAS-TICKED]' from visible slice ROWS at IDX."
  (let* ((n (length rows))
         (unread 0)
         (total 0)
         (ticked 0)
         (i idx)
         (stop nil))
    (while (and (< i n) (not stop))
      (let* ((r (aref rows i))
             (d (aref r 1))
             (mf (aref r 3)))
        (if (and (> i idx) (= d 0))
            (setq stop t)
          (setq total (1+ total))
          (when (/= (logand mf nnus-mflag-unread) 0)
            (setq unread (1+ unread)))
          (when (/= (logand mf nnus-mflag-ticked) 0)
            (setq ticked 1))
          (setq i (1+ i)))))
    (vector unread total ticked)))

(defun nnus-summary-format--thread-meta-at (ctx idx)
  "Return `[UNREAD TOTAL HAS-TICKED]' for row IDX in CTX."
  (or (nnus-summary-format--vec-at (plist-get ctx :thread-meta) idx)
      (nnus-summary-format--fallback-thread-meta
       (plist-get ctx :rows) idx)))

(defun nnus-summary-format--base-leading-w (layout group-kind)
  "Return stable base leading width for LAYOUT and GROUP-KIND."
  (cond
   ((eql group-kind 4) 2)
   ((eq layout 'two-line) 4)
   (t 8)))

(defun nnus-summary-format--count-badge-width
    (meta collapsed-p ascii-p)
  "Return width of thread count badge for META, COLLAPSED-P, ASCII-P."
  (let* ((u (nnus-render-compact-count (aref meta 0)))
         (tot (nnus-render-compact-count (aref meta 1)))
         (tick (> (aref meta 2) 0))
         (base (+ (length u) 1 (length tot))))
    (if collapsed-p
        (+ (if ascii-p 3 1) (if tick 1 0) base)
      base)))

(defun nnus-summary-format--compute-leading-w (ctx)
  "Return leading column width (`<= 12ch') for viewport CTX."
  (let* ((layout (plist-get ctx :layout))
         (gkind (plist-get ctx :group-kind))
         (base (nnus-summary-format--base-leading-w layout gkind))
         (rows (plist-get ctx :rows))
         (ascii-p (eq (plist-get ctx :gstyle) 'ascii))
         (w base))
    (when (eq layout 'thread)
      (dotimes (i (length rows))
        (let* ((r (aref rows i))
               (d (aref r 1))
               (tf (aref r 2))
               (col (/= (logand tf nnus-tflag-collapsed) 0)))
          (when (or (= d 0) col)
            (let* ((meta (nnus-summary-format--thread-meta-at ctx i))
                   (bw (nnus-summary-format--count-badge-width
                        meta col ascii-p)))
              (when (> bw w)
                (setq w (min 12 bw))))))))
    w))

;;;; Tree Guide Compression and Author/Recipient Formatting

(defun nnus-summary-format--compress-guide
    (guide depth tflags max-w style ascii-p)
  "Format thread GUIDE at DEPTH with TFLAGS within MAX-W columns.
STYLE selects guide glyph preset and ASCII-P forces ASCII fallback.
Applies loose-thread dashed glyphs and collapses deep subtrees as
`│ …[N]├─ ' when wider than MAX-W."
  (let* ((eff-style (if (or (null style) (eq style 'auto))
                        (if ascii-p 'ascii 'unicode)
                      style))
         (base (nnus-render-format-guide guide eff-style nil))
         (loose-mask (logior nnus-tflag-subject-fallback
                             nnus-tflag-cycle-broken
                             nnus-tflag-refs-inconsistent
                             nnus-tflag-provisional-parent))
         (loose-p (/= (logand tflags loose-mask) 0))
         (last-p (/= (logand tflags nnus-tflag-last-child) 0))
         (styled
          (if (and loose-p (not (string-empty-p base)))
              (pcase eff-style
                ('ascii
                 (replace-regexp-in-string
                  "[+`]-\\'" (if last-p "`~" ":~") base t t))
                ('compact
                 (replace-regexp-in-string
                  "[├└]\\'" (if last-p "╰" "┆") base t t))
                (_
                 (replace-regexp-in-string
                  "[├└]─\\'" (if last-p "╰┈" "┆┈") base t t)))
            base))
         (out (if (or (string-empty-p styled)
                      (string-suffix-p " " styled))
                  styled
                (concat styled " "))))
    (if (<= (string-width out) max-w)
        out
      (let* ((hidden (max 1 (- depth 2)))
             (tail (pcase eff-style
                     ('ascii (if last-p "`- " "+- "))
                     ('compact
                      (cond
                       (loose-p (if last-p "╰ " "┆ "))
                       (t (if last-p "└ " "├ "))))
                     (_
                      (cond
                       (loose-p (if last-p "╰┈ " "┆┈ "))
                       (t (if last-p "└─ " "├─ "))))))
             (pfx (if (eq eff-style 'ascii)
                      (format "| ..[%d]%s" hidden tail)
                    (format "│ …[%d]%s" hidden tail))))
        (if (<= (string-width pfx) max-w)
            pfx
          (nnus-render-fit-width tail (max 2 max-w) ascii-p))))))

(defun nnus-summary-format--author-display (row recips ctx ascii-p)
  "Format author display string for ROW with RECIPS, CTX, and ASCII-P.
Handles `→ To/Newsgroups' for self-authored or archive messages and
`» › c ≈' recipient relationship prefixes."
  (let* ((raw-from (nnus-render-sanitize-line (aref row 6)))
         (astyle (plist-get ctx :author-style))
         (uaddrs (plist-get ctx :user-addresses))
         (gkind (plist-get ctx :group-kind))
         (to (and (listp recips) (plist-get recips :to)))
         (cc (and (listp recips) (plist-get recips :cc)))
         (list-id (and (listp recips) (plist-get recips :list_id)))
         (ngs (and (listp recips) (plist-get recips :newsgroups)))
         (self-p (or (eql gkind 6)
                     (nnus-summary-format--addr-match-p
                      raw-from uaddrs)))
         (arrow (if ascii-p "-> " "→ ")))
    (cond
     ((and self-p (stringp to) (not (string-empty-p to)))
      (concat arrow (nnus-render-format-author to astyle)))
     ((and self-p (stringp ngs) (not (string-empty-p ngs)))
      (concat arrow (nnus-render-sanitize-line ngs)))
     (t
      (let* ((name (nnus-render-format-author raw-from astyle))
             (base (if (string-empty-p name) "(unknown)" name))
             (rel
              (cond
               ((and uaddrs
                     (nnus-summary-format--addr-match-p to uaddrs))
                (if (string-search "," to)
                    (if ascii-p "> " "› ")
                  (if ascii-p ">> " "» ")))
               ((and uaddrs
                     (nnus-summary-format--addr-match-p cc uaddrs))
                "c ")
               ((and (stringp list-id) (not (string-empty-p list-id)))
                (if ascii-p "= " "≈ "))
               (t ""))))
        (concat rel base))))))

;;;; Slot and Group Segment Emitters

(defun nnus-summary-format--emit-leading-slots
    (b slots leading-w content-col slot-align gstyle graphic-p
       tbl row-props bg-face)
  "Emit leading SLOTS vector into builder B aligned to CONTENT-COL."
  (let ((present nil))
    (dotimes (i (length slots))
      (when (aref slots i)
        (push (cons i (aref slots i)) present)))
    (setq present (nreverse present))
    (let ((m (length present))
          (k 0)
          (slot-count (length slots)))
      (dolist (entry present)
        (let* ((idx (car entry))
               (pair (cdr entry))
               (key (car pair))
               (face (nnus-render-compose-face
                      (nnus-render-glyph-face (cdr pair) key gstyle)
                      bg-face))
               (g (nnus-render-glyph key tbl))
               (col (if (eq slot-align 'fixed)
                        (- content-col 1 (* 2 (- slot-count idx)))
                      (- content-col 1 (* 2 (- m k)))))
               (eff-col (max 2 (if graphic-p (+ col 0.3) col))))
          (nnus-render-seg-emit-spacer
           b (nnus-render-align-spacer eff-col)
           (append (list 'face (or bg-face 'default)) row-props))
          (nnus-render-seg-emit
           b g (append (list 'face face) row-props))
          (setq k (1+ k))))
      (ignore leading-w)
      (nnus-render-seg-emit-spacer
       b (nnus-render-align-spacer content-col)
       (append (list 'face (or bg-face 'default)) row-props)))))

(defun nnus-summary-format--emit-count-lead
    (b meta collapsed-p content-col gstyle graphic-p tbl
       row-props bg-face)
  "Emit right-aligned thread count badge into B before CONTENT-COL.
META, COLLAPSED-P, GSTYLE, GRAPHIC-P, TBL, ROW-PROPS, and BG-FACE
control the badge content and styling."
  (let* ((ascii-p (eq gstyle 'ascii))
         (u (aref meta 0))
         (tot (aref meta 1))
         (tick (> (aref meta 2) 0))
         (u-str (nnus-render-compact-count u))
         (t-str (nnus-render-compact-count tot))
         (cface (nnus-render-compose-face
                 (if (> u 0)
                     'nnus-summary-thread-count-unread
                   'nnus-summary-thread-count)
                 bg-face))
         (bw (nnus-summary-format--count-badge-width
              meta collapsed-p ascii-p))
         (col (max 2 (- content-col 1 bw))))
    (nnus-render-seg-emit-spacer
     b (nnus-render-align-spacer col)
     (append (list 'face (or bg-face 'default)) row-props))
    (when collapsed-p
      (let* ((fg (if ascii-p "[+]" (nnus-render-glyph
                                    'thread-folded tbl)))
             (ff (nnus-render-compose-face
                  (nnus-render-glyph-face
                   'nnus-ui-muted 'thread-folded gstyle)
                  bg-face)))
        (nnus-render-seg-emit
         b fg (append (list 'face ff) row-props)))
      (when tick
        (let* ((tg (nnus-render-glyph 'ticked tbl))
               (tf (nnus-render-compose-face
                    (nnus-render-glyph-face
                     'nnus-summary-ticked 'ticked gstyle)
                    bg-face)))
          (nnus-render-seg-emit
           b tg (append (list 'face tf) row-props)))))
    (nnus-render-seg-emit
     b (concat u-str "/" t-str)
     (append (list 'face cface) row-props))
    (ignore graphic-p)
    (nnus-render-seg-emit-spacer
     b (nnus-render-align-spacer content-col)
     (append (list 'face (or bg-face 'default)) row-props))))

(defun nnus-summary-format--emit-content-slots
    (b content gstyle tbl row-props bg-face max-badge-w ascii-p)
  "Emit inline CONTENT slots and micro-badge into B.
GSTYLE, TBL, ROW-PROPS, BG-FACE, MAX-BADGE-W, and ASCII-P control
glyph lookup, face composition, and micro-badge truncation."
  (let ((pairs (car content))
        (badge (and (> max-badge-w 0) (cdr content))))
    (when (or pairs badge)
      (nnus-render-seg-emit
       b " " (append (list 'face (or bg-face 'default)) row-props)))
    (dolist (p pairs)
      (let* ((key (car p))
             (g (nnus-render-glyph key tbl))
             (face (nnus-render-compose-face
                    (nnus-render-glyph-face (cdr p) key gstyle)
                    bg-face)))
        (nnus-render-seg-emit
         b g (append (list 'face face) row-props))
        (nnus-render-seg-emit
         b " " (append (list 'face (or bg-face 'default))
                       row-props))))
    (when badge
      (let ((txt (nnus-summary-format--format-micro-badge
                  (car badge) max-badge-w ascii-p))
            (bf (nnus-render-compose-face (cdr badge) bg-face)))
        (nnus-render-seg-emit
         b txt (append (list 'face bf) row-props))))))

(defun nnus-summary-format--content-slots-width
    (content max-badge-w &optional gstyle)
  "Return column width of CONTENT slots capped by MAX-BADGE-W in GSTYLE."
  (let ((pairs (car content))
        (badge (cdr content)))
    (if (and (null pairs) (null badge))
        0
      (let ((pw 0))
        (dolist (p pairs)
          (setq pw (+ pw 1 (nnus-render-glyph-cells (car p) gstyle))))
        (+ 1 pw
           (if (and badge (> max-badge-w 0))
               (min max-badge-w
                    (nnus-render-visual-width (car badge) gstyle))
             0))))))

;;;; Right-Docked Optional Groups Priority Packing

(defun nnus-summary-format--pack-right-groups
    (groups max-right-w &optional gstyle)
  "Drop lowest-priority optional GROUPS until total width `<= MAX-RIGHT-W'.
Each element of GROUPS is `(ORDER PRIORITY TEXT FACE)'.  Items with
`PRIORITY = 100' (date) are kept last and dropped only when even a
single item exceeds MAX-RIGHT-W.  GSTYLE accounts for wide GUI glyphs.
Returns `(KEPT . WIDTH)' ordered by ascending `ORDER'."
  (let ((active nil)
        (total-w 0)
        (cnt 0))
    (dolist (g groups)
      (let ((txt (nth 2 g)))
        (unless (string-empty-p txt)
          (let ((gw (nnus-render-visual-width txt gstyle)))
            (push (cons gw g) active)
            (setq total-w (+ total-w gw (if (> cnt 0) 2 0))
                  cnt (1+ cnt))))))
    (setq active (nreverse active))
    (while (and (> total-w max-right-w) (> cnt 1))
      (let ((drop nil))
        (dolist (pair active)
          (let ((prio (nth 1 (cdr pair))))
            (when (and (< prio 100)
                       (or (null drop) (< prio (nth 1 (cdr drop)))))
              (setq drop pair))))
        (if (null drop)
            (setq cnt 0)
          (setq active (delq drop active)
                cnt (1- cnt)
                total-w (- total-w (car drop) (if (> cnt 0) 2 0))))))
    (if (> total-w max-right-w)
        (cons nil 0)
      (cons (mapcar #'cdr active) total-w))))

(defun nnus-summary-format--emit-right-groups
    (b packed row-props bg-face)
  "Emit right-docked PACKED `(GROUPS . WIDTH)' into B with ROW-PROPS.
BG-FACE applies optional graphic surface tinting.  Leaves the outer
1ch safe gap implicit so lines never touch column `right'."
  (let ((groups (car packed))
        (rw (cdr packed))
        (first t))
    (if (> rw 0)
        (progn
          (nnus-render-seg-emit-spacer
           b (nnus-render-align-right-spacer (+ 2 rw))
           (append (list 'face (or bg-face 'default)) row-props))
          (dolist (g groups)
            (unless first
              (nnus-render-seg-emit
               b "  " (append (list 'face (or bg-face 'default))
                              row-props)))
            (setq first nil)
            (nnus-render-seg-emit
             b (nth 2 g)
             (append (list 'face (nnus-render-compose-face
                                  (nth 3 g) bg-face))
                     row-props))))
      (when bg-face
        (nnus-render-seg-emit-spacer
         b (nnus-render-align-right-spacer 2)
         (append (list 'face bg-face) row-props)))))
  (when bg-face
    (nnus-render-seg-emit
     b " " (append (list 'face bg-face) row-props)))
  (nnus-render-seg-emit b "\n" '(read-only t front-sticky t)))

(defun nnus-summary-format--date-cell (row upd-ts ctx)
  "Return `(TEXT FACE UNDATED-P)' for ROW using UPD-TS and CTX."
  (let* ((raw-ts (aref row 4))
         (mflags (aref row 3))
         (unread (/= (logand mflags nnus-mflag-unread) 0))
         (dstyle (plist-get ctx :date-style))
         (dfmt (plist-get ctx :date-format))
         (now (plist-get ctx :now))
         (has-upd (and (integerp upd-ts) (> upd-ts 0)
                       (or (not (integerp raw-ts))
                           (> upd-ts (+ raw-ts 60))))))
    (cond
     ((and (integerp raw-ts) (> raw-ts 0))
      (let* ((base (nnus-render-format-date
                    (if has-upd upd-ts raw-ts) dstyle dfmt now))
             (txt (if has-upd (concat "upd " base) base))
             (face (if unread
                       'nnus-summary-date-unread
                     'nnus-summary-date-read)))
        (list txt face nil)))
     (t
      (list "None" 'nnus-ui-warning t)))))

(defun nnus-summary-format--origin-text (orig max-w ascii-p)
  "Format origin vector `[GID NAME ARTNUM]' ORIG within MAX-W.
ASCII-P selects ASCII ellipsis when truncating."
  (if (and (vectorp orig) (> (length orig) 1) (stringp (aref orig 1)))
      (nnus-summary-format--format-origin (aref orig 1) max-w ascii-p)
    ""))

;;;; Line-Level Renderers (Thread, Two-Line, Single-Line)

(defun nnus-summary-format--emit-gutter
    (b active-p tbl gstyle bg-face row-props)
  "Emit 1ch safe-gap and 1ch left-pad into builder B.
ACTIVE-P selects the active reading bar from TBL under GSTYLE, styled
with BG-FACE and ROW-PROPS."
  (if active-p
      (nnus-render-seg-emit
       b (nnus-render-glyph 'active-bar tbl)
       (append (list 'face (nnus-render-glyph-face
                            'nnus-summary-active-bar
                            'active-bar gstyle))
               row-props))
    (nnus-render-seg-emit b " " (append '(face default) row-props)))
  (nnus-render-seg-emit
   b " " (append (list 'face (or bg-face 'default)) row-props)))

(defun nnus-summary-format--entry-env (row idx gidx ctx leading-w)
  "Build shared resolved entry environment plist for ROW at IDX/GIDX.
CTX supplies viewport context and LEADING-W sets left gutter width."
  (let* ((aid (aref row 0))
         (tflags (aref row 2))
         (mflags (aref row 3))
         (score (aref row 8))
         (w (plist-get ctx :width))
         (eff-lw (min leading-w (max 0 (- w 8))))
         (content-col (min (+ 3 eff-lw) (max 2 (- w 4))))
         (gstyle (plist-get ctx :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (graphic-p (plist-get ctx :graphic-p))
         (active-p (eql aid (plist-get ctx :active-aid)))
         (orig (nnus-summary-format--vec-at
                (plist-get ctx :origins) idx))
         (labels (nnus-summary-format--vec-at
                  (plist-get ctx :labels) idx))
         (recips (nnus-summary-format--vec-at
                  (plist-get ctx :recipients) idx))
         (rev-info (nnus-summary-format--vec-at
                    (plist-get ctx :revisions) idx))
         (upd-ts (nnus-summary-format--vec-at
                  (plist-get ctx :updated) idx))
         (dcell (nnus-summary-format--date-cell row upd-ts ctx))
         (bg-face (cond
                   ((not graphic-p) nil)
                   (active-p 'nnus-summary-active)
                   ((nth 2 dcell) 'nnus-summary-undated)
                   (t nil)))
         (raw-subj (nnus-render-sanitize-line (aref row 7)))
         (empty-subj (string-empty-p raw-subj))
         (subj (if empty-subj "(no subject)" raw-subj))
         (sface (if empty-subj
                    'nnus-summary-dormant
                  (nnus-summary-format--subject-face mflags score))))
    (list :w w :leading-w leading-w :content-col content-col
          :gstyle gstyle :ascii-p ascii-p :graphic-p graphic-p
          :tbl (nnus-render-glyph-table gstyle)
          :active-p active-p
          :slot-align (or (plist-get ctx :slot-align) 'compact)
          :skind (plist-get ctx :server-kind)
          :mflags mflags :tflags tflags :bg-face bg-face
          :row-props (list 'nnus-aid aid 'nnus-index gidx
                           'nnus-mflags mflags 'nnus-tflags tflags
                           'read-only t 'front-sticky t)
          :empty-subj empty-subj :subj subj :sface sface
          :recips recips :dcell dcell
          :content (nnus-summary-format--content-slots
                    row rev-info gstyle)
          :lbl-txt (if labels
                       (nnus-render-format-labels
                        labels (if (> w 86) 24 16) ascii-p)
                     "")
          :size-txt (nnus-render-format-bytes
                     (nnus-summary-format--row-bytes row))
          :orig-txt (nnus-summary-format--origin-text
                     orig (if (> w 86) 18 14) ascii-p)
          :inner-avail (max 1 (- w content-col 2)))))

(defun nnus-summary-format--content-budget
    (inner packed content gstyle &optional min-body)
  "Compute `(LEFT-AVAIL BADGE-MAX CONTENT-W SHOW-C)' for content slots.
INNER is remaining width, PACKED is `(GROUPS . W)' from right packing,
CONTENT is the slot pair, GSTYLE selects glyph widths, and MIN-BODY is
minimum space reserved for subject or author text."
  (let* ((rw (cdr packed))
         (left-avail (max 1 (- inner rw (if (> rw 0) 2 0))))
         (badge-max (if (>= left-avail 20)
                        (min 34 (floor (* 0.45 left-avail)))
                      0))
         (cw (nnus-summary-format--content-slots-width
              content badge-max gstyle))
         (show-c (<= (+ cw (or min-body 4)) left-avail)))
    (list left-avail badge-max cw show-c)))

(defun nnus-summary-format--emit-thread-collapsed
    (b idx ctx env right-cand)
  "Emit a collapsed thread row for IDX into B using CTX, ENV, RIGHT-CAND.
Returns `(INTERACT-POS . INTERACT-LINES)'."
  (let* ((lbeg (nth 2 b))
         (inner (plist-get env :inner-avail))
         (gstyle (plist-get env :gstyle))
         (ascii-p (plist-get env :ascii-p))
         (content (plist-get env :content))
         (row-props (plist-get env :row-props))
         (bg-face (plist-get env :bg-face))
         (packed (nnus-summary-format--pack-right-groups
                  right-cand (max 0 (- inner 18)) gstyle))
         (cb (nnus-summary-format--content-budget
              inner packed content gstyle 4))
         (subj-fit (nnus-render-fit-width
                    (plist-get env :subj)
                    (max 1 (- (nth 0 cb)
                              (if (nth 3 cb) (nth 2 cb) 0)))
                    ascii-p))
         (interact-pos 0))
    (nnus-summary-format--emit-gutter
     b (plist-get env :active-p) (plist-get env :tbl)
     gstyle bg-face row-props)
    (nnus-summary-format--emit-count-lead
     b (nnus-summary-format--thread-meta-at ctx idx) t
     (plist-get env :content-col) gstyle
     (plist-get env :graphic-p) (plist-get env :tbl) row-props bg-face)
    (setq interact-pos (nth 2 b))
    (nnus-render-seg-emit
     b subj-fit
     (append (list 'face (nnus-render-compose-face
                          (plist-get env :sface) bg-face)
                   'mouse-face 'highlight)
             row-props))
    (when (nth 3 cb)
      (nnus-summary-format--emit-content-slots
       b content gstyle (plist-get env :tbl)
       row-props bg-face (nth 1 cb) ascii-p))
    (nnus-summary-format--emit-right-groups b packed row-props bg-face)
    (cons interact-pos (list (cons lbeg (1- (nth 2 b)))))))

(defun nnus-summary-format--emit-thread-root
    (b row idx ctx env right-cand)
  "Emit virtual Thread Head and root member ROW into B using ENV.
IDX, CTX, and RIGHT-CAND configure metadata and right-side columns."
  (let* ((meta (nnus-summary-format--thread-meta-at ctx idx))
         (inner (plist-get env :inner-avail))
         (gstyle (plist-get env :gstyle))
         (ascii-p (plist-get env :ascii-p))
         (row-props (plist-get env :row-props))
         (bg-face (plist-get env :bg-face))
         (orig-txt (plist-get env :orig-txt))
         (h-face (cond ((plist-get env :empty-subj) 'nnus-summary-dormant)
                       ((> (aref meta 0) 0) 'nnus-summary-thread-unread)
                       (t 'nnus-summary-thread-read)))
         (h-right (if (string-empty-p orig-txt)
                      (cons nil 0)
                    (nnus-summary-format--pack-right-groups
                     (list (list 0 5 orig-txt 'nnus-summary-origin))
                     (max 0 (- inner 16)) gstyle)))
         (h-subj (nnus-render-fit-width
                  (plist-get env :subj)
                  (max 1 (- inner (cdr h-right)
                            (if (> (cdr h-right) 0) 2 0)))
                  ascii-p)))
    (nnus-summary-format--emit-gutter
     b nil (plist-get env :tbl) gstyle nil row-props)
    (nnus-summary-format--emit-count-lead
     b meta nil (plist-get env :content-col) gstyle
     (plist-get env :graphic-p) (plist-get env :tbl) row-props nil)
    (nnus-render-seg-emit
     b h-subj (append (list 'face h-face 'mouse-face 'highlight)
                      row-props))
    (nnus-summary-format--emit-right-groups b h-right row-props nil)
    (let* ((lbeg (nth 2 b))
           (slots (nnus-summary-format--status-slots
                   row (plist-get env :skind)))
           (packed (nnus-summary-format--pack-right-groups
                    right-cand (max 0 (- inner 16)) gstyle))
           (content (plist-get env :content))
           (cb (nnus-summary-format--content-budget
                inner packed content gstyle 4))
           (auth (nnus-summary-format--author-display
                  row (plist-get env :recips) ctx ascii-p))
           (aface (nnus-summary-format--author-face
                   (plist-get env :mflags)))
           (auth-fit (nnus-render-fit-width
                      auth (max 1 (- (nth 0 cb)
                                     (if (nth 3 cb) (nth 2 cb) 0)))
                      ascii-p))
           (interact-pos 0))
      (nnus-summary-format--emit-gutter
       b (plist-get env :active-p) (plist-get env :tbl)
       gstyle bg-face row-props)
      (nnus-summary-format--emit-leading-slots
       b slots (plist-get env :leading-w) (plist-get env :content-col)
       (plist-get env :slot-align) gstyle
       (plist-get env :graphic-p) (plist-get env :tbl)
       row-props bg-face)
      (setq interact-pos (nth 2 b))
      (nnus-render-seg-emit
       b auth-fit
       (append (list 'face (nnus-render-compose-face aface bg-face)
                     'mouse-face 'highlight)
               row-props))
      (when (nth 3 cb)
        (nnus-summary-format--emit-content-slots
         b content gstyle (plist-get env :tbl)
         row-props bg-face (nth 1 cb) ascii-p))
      (nnus-summary-format--emit-right-groups b packed row-props bg-face)
      (cons interact-pos (list (cons lbeg (1- (nth 2 b))))))))

(defun nnus-summary-format--emit-thread-child
    (b row idx ctx env right-cand)
  "Emit child thread member ROW at IDX into B using CTX, ENV, RIGHT-CAND."
  (let* ((lbeg (nth 2 b))
         (inner (plist-get env :inner-avail))
         (gstyle (plist-get env :gstyle))
         (ascii-p (plist-get env :ascii-p))
         (row-props (plist-get env :row-props))
         (bg-face (plist-get env :bg-face))
         (slots (nnus-summary-format--status-slots
                 row (plist-get env :skind)))
         (guide (or (nnus-summary-format--vec-at
                     (plist-get ctx :guides) idx)
                    ""))
         (packed (nnus-summary-format--pack-right-groups
                  right-cand (max 0 (- inner 18)) gstyle))
         (content (plist-get env :content))
         (cb (nnus-summary-format--content-budget
              inner packed content gstyle 6))
         (left-avail (nth 0 cb))
         (badge-max (nth 1 cb))
         (show-c (nth 3 cb))
         (eff-cw (if show-c (nth 2 cb) 0))
         (tree-cap (max 0 (min (floor (* 0.42 left-avail))
                               (- left-avail eff-cw 4))))
         (gstr (if (>= tree-cap 2)
                   (nnus-summary-format--compress-guide
                    guide (aref row 1) (plist-get env :tflags) tree-cap
                    (plist-get ctx :guide-style) ascii-p)
                 ""))
         (rem-left (max 1 (- left-avail (string-width gstr) eff-cw)))
         (auth (nnus-summary-format--author-display
                row (plist-get env :recips) ctx ascii-p))
         (aface (nnus-summary-format--author-face
                 (plist-get env :mflags)))
         (subj-chg (/= (logand (nnus-summary-format--row-xflags row)
                               nnus-xflag-subject-changed)
                       0))
         (auth-w (if subj-chg
                     (min rem-left
                          (max 12 (min 24 (string-width auth))))
                   rem-left))
         (auth-fit (nnus-render-fit-width auth auth-w ascii-p))
         (after-auth (- rem-left (string-width auth-fit)))
         (chg-sep (if ascii-p " -- " " — "))
         (chg-txt (when (and subj-chg (>= after-auth 10))
                    (nnus-render-fit-width
                     (plist-get env :subj)
                     (- after-auth (string-width chg-sep)) ascii-p)))
         (interact-pos 0))
    (nnus-summary-format--emit-gutter
     b (plist-get env :active-p) (plist-get env :tbl)
     gstyle bg-face row-props)
    (nnus-summary-format--emit-leading-slots
     b slots (plist-get env :leading-w) (plist-get env :content-col)
     (plist-get env :slot-align) gstyle
     (plist-get env :graphic-p) (plist-get env :tbl) row-props bg-face)
    (when (> (length gstr) 0)
      (nnus-render-seg-emit
       b gstr (append (list 'face (nnus-render-compose-face
                                   'nnus-summary-tree bg-face))
                      row-props)))
    (setq interact-pos (nth 2 b))
    (nnus-render-seg-emit
     b auth-fit
     (append (list 'face (nnus-render-compose-face aface bg-face)
                   'mouse-face 'highlight)
             row-props))
    (when chg-txt
      (nnus-render-seg-emit
       b chg-sep (append (list 'face (nnus-render-compose-face
                                      'nnus-ui-muted bg-face))
                         row-props))
      (nnus-render-seg-emit
       b chg-txt (append (list 'face (nnus-render-compose-face
                                      (plist-get env :sface) bg-face))
                         row-props)))
    (when show-c
      (nnus-summary-format--emit-content-slots
       b content gstyle (plist-get env :tbl)
       row-props bg-face badge-max ascii-p))
    (nnus-summary-format--emit-right-groups b packed row-props bg-face)
    (cons interact-pos (list (cons lbeg (1- (nth 2 b)))))))

(defun nnus-summary-format--format-entry-thread
    (b row idx gidx ctx leading-w)
  "Format ROW at IDX (global GIDX) in `thread' layout into B.
CTX supplies viewport context and LEADING-W sets the left gutter.
Returns `(INTERACT-POS . INTERACT-LINES)'."
  (let* ((env (nnus-summary-format--entry-env row idx gidx ctx leading-w))
         (dcell (plist-get env :dcell))
         (right-cand (list (list 0 -1 (plist-get env :lbl-txt)
                                 'nnus-summary-label)
                           (list 1 10 (plist-get env :size-txt)
                                 'nnus-ui-muted)
                           (list 2 100 (nth 0 dcell) (nth 1 dcell)))))
    (cond
     ((/= (logand (plist-get env :tflags) nnus-tflag-collapsed) 0)
      (nnus-summary-format--emit-thread-collapsed
       b idx ctx env right-cand))
     ((= (aref row 1) 0)
      (nnus-summary-format--emit-thread-root
       b row idx ctx env right-cand))
     (t
      (nnus-summary-format--emit-thread-child
       b row idx ctx env right-cand)))))

(defun nnus-summary-format--emit-two-line-meta
    (b row idx ctx env bot-slots)
  "Emit second line of a `two-line' card for ROW at IDX into B.
CTX, ENV, and BOT-SLOTS supply metadata and bottom leading slots."
  (let* ((l2-beg (nth 2 b))
         (inner (plist-get env :inner-avail))
         (gstyle (plist-get env :gstyle))
         (ascii-p (plist-get env :ascii-p))
         (row-props (plist-get env :row-props))
         (bg-face (plist-get env :bg-face))
         (dcell (plist-get env :dcell))
         (r2 (nnus-summary-format--pack-right-groups
              (list (list 0 10 (plist-get env :size-txt) 'nnus-ui-muted)
                    (list 1 100 (nth 0 dcell) (nth 1 dcell)))
              (max 0 (- inner 14)) gstyle))
         (content (plist-get env :content))
         (cb (nnus-summary-format--content-budget
              inner r2 content gstyle 4))
         (badge-max (nth 1 cb))
         (show-c (nth 3 cb))
         (rem-left (max 1 (- (nth 0 cb) (if show-c (nth 2 cb) 0))))
         (recips (plist-get env :recips))
         (auth (nnus-summary-format--author-display
                row recips ctx ascii-p))
         (aface (nnus-summary-format--author-face
                 (plist-get env :mflags)))
         (rsv (nnus-summary-format--vec-at (plist-get ctx :rsv) idx))
         (url (and (listp recips) (plist-get recips :url)))
         (note-raw
          (cond ((and (integerp rsv) (> rsv 0)) (format "BM25 %d%%" rsv))
                ((plist-get ctx :like-fallback) "LIKE fallback")
                ((and (stringp url) (not (string-empty-p url))) url)
                (t nil)))
         (auth-w (if note-raw
                     (min rem-left
                          (max 12 (min 24 (string-width auth))))
                   rem-left))
         (auth-fit (nnus-render-fit-width auth auth-w ascii-p))
         (note-avail (- rem-left (string-width auth-fit) 3))
         (note-fit
          (when (and note-raw (>= note-avail 12))
            (if (string-match-p "https?://" note-raw)
                (nnus-render-truncate-middle note-raw note-avail ascii-p)
              (nnus-render-fit-width note-raw note-avail ascii-p)))))
    (nnus-summary-format--emit-gutter
     b (plist-get env :active-p) (plist-get env :tbl)
     gstyle bg-face row-props)
    (nnus-summary-format--emit-leading-slots
     b bot-slots (plist-get env :leading-w) (plist-get env :content-col)
     (plist-get env :slot-align) gstyle
     (plist-get env :graphic-p) (plist-get env :tbl) row-props bg-face)
    (nnus-render-seg-emit
     b auth-fit
     (append (list 'face (nnus-render-compose-face aface bg-face))
             row-props))
    (when note-fit
      (nnus-render-seg-emit
       b (if ascii-p " | " " · ")
       (append (list 'face (nnus-render-compose-face
                            'nnus-ui-muted bg-face))
               row-props))
      (nnus-render-seg-emit
       b note-fit
       (append (list 'face (nnus-render-compose-face
                            'nnus-summary-origin bg-face))
               row-props)))
    (when show-c
      (nnus-summary-format--emit-content-slots
       b content gstyle (plist-get env :tbl)
       row-props bg-face badge-max ascii-p))
    (nnus-summary-format--emit-right-groups b r2 row-props bg-face)
    (cons l2-beg (1- (nth 2 b)))))

(defun nnus-summary-format--format-entry-two-line
    (b row idx gidx ctx leading-w)
  "Format ROW at IDX (global GIDX) as a `two-line' card into B.
CTX supplies viewport context and LEADING-W sets the left gutter."
  (let* ((env (nnus-summary-format--entry-env row idx gidx ctx leading-w))
         (slots (nnus-summary-format--status-slots
                 row (plist-get env :skind)))
         (top-slots (vector (aref slots 2) (aref slots 3)))
         (bot-slots (vector (aref slots 0) (aref slots 1)))
         (inner (plist-get env :inner-avail))
         (gstyle (plist-get env :gstyle))
         (row-props (plist-get env :row-props))
         (bg-face (plist-get env :bg-face))
         (r1 (nnus-summary-format--pack-right-groups
              (list (list 0 5 (plist-get env :orig-txt)
                          'nnus-summary-origin)
                    (list 1 -1 (plist-get env :lbl-txt)
                          'nnus-summary-label))
              (max 0 (- inner 20)) gstyle))
         (s-fit (nnus-render-fit-width
                 (plist-get env :subj)
                 (max 1 (- inner (cdr r1) (if (> (cdr r1) 0) 2 0)))
                 (plist-get env :ascii-p)))
         (l1-beg (nth 2 b))
         (interact-pos 0))
    (nnus-summary-format--emit-gutter
     b (plist-get env :active-p) (plist-get env :tbl)
     gstyle bg-face row-props)
    (nnus-summary-format--emit-leading-slots
     b top-slots (plist-get env :leading-w) (plist-get env :content-col)
     (plist-get env :slot-align) gstyle
     (plist-get env :graphic-p) (plist-get env :tbl) row-props bg-face)
    (setq interact-pos (nth 2 b))
    (nnus-render-seg-emit
     b s-fit (append (list 'face (nnus-render-compose-face
                                  (plist-get env :sface) bg-face)
                           'mouse-face 'highlight)
                     row-props))
    (nnus-summary-format--emit-right-groups b r1 row-props bg-face)
    (let ((l1-span (cons l1-beg (1- (nth 2 b))))
          (l2-span (nnus-summary-format--emit-two-line-meta
                    b row idx ctx env bot-slots)))
      (cons interact-pos (list l1-span l2-span)))))

(defun nnus-summary-format--format-entry-single-line
    (b row idx gidx ctx leading-w)
  "Format ROW at IDX (global GIDX) as a `single-line' row into B.
CTX supplies viewport context and LEADING-W sets the left gutter."
  (let* ((env (nnus-summary-format--entry-env row idx gidx ctx leading-w))
         (w (plist-get env :w))
         (inner (plist-get env :inner-avail))
         (gstyle (plist-get env :gstyle))
         (ascii-p (plist-get env :ascii-p))
         (row-props (plist-get env :row-props))
         (bg-face (plist-get env :bg-face))
         (dcell (plist-get env :dcell))
         (slots (nnus-summary-format--status-slots
                 row (plist-get env :skind)))
         (subj-floor (if (>= w 100) 34 22))
         (auth-txt (nnus-render-fit-width
                    (nnus-summary-format--author-display
                     row (plist-get env :recips) ctx ascii-p)
                    (if (> w 86) 18 14) ascii-p))
         (aface (nnus-summary-format--author-face
                 (plist-get env :mflags)))
         (packed (nnus-summary-format--pack-right-groups
                  (list (list 0 -1 (plist-get env :lbl-txt)
                              'nnus-summary-label)
                        (list 1 5 (plist-get env :orig-txt)
                              'nnus-summary-origin)
                        (list 2 10 (plist-get env :size-txt)
                              'nnus-ui-muted)
                        (list 3 20 auth-txt aface)
                        (list 4 100 (nth 0 dcell) (nth 1 dcell)))
                  (max 0 (- inner subj-floor 2)) gstyle))
         (content (plist-get env :content))
         (cb (nnus-summary-format--content-budget
              inner packed content gstyle 4))
         (badge-max (nth 1 cb))
         (show-c (nth 3 cb))
         (subj-fit (nnus-render-fit-width
                    (plist-get env :subj)
                    (max 1 (- (nth 0 cb) (if show-c (nth 2 cb) 0)))
                    ascii-p))
         (lbeg (nth 2 b))
         (interact-pos 0))
    (nnus-summary-format--emit-gutter
     b (plist-get env :active-p) (plist-get env :tbl)
     gstyle bg-face row-props)
    (nnus-summary-format--emit-leading-slots
     b slots (plist-get env :leading-w) (plist-get env :content-col)
     (plist-get env :slot-align) gstyle
     (plist-get env :graphic-p) (plist-get env :tbl) row-props bg-face)
    (setq interact-pos (nth 2 b))
    (nnus-render-seg-emit
     b subj-fit
     (append (list 'face (nnus-render-compose-face
                          (plist-get env :sface) bg-face)
                   'mouse-face 'highlight)
             row-props))
    (when show-c
      (nnus-summary-format--emit-content-slots
       b content gstyle (plist-get env :tbl)
       row-props bg-face badge-max ascii-p))
    (nnus-summary-format--emit-right-groups b packed row-props bg-face)
    (cons interact-pos (list (cons lbeg (1- (nth 2 b)))))))

;;;; Padding, Banners, and Public Entry Points

(defun nnus-summary-format-row-height
    (rows idx layout graphic-p entry-pad inner-pad)
  "Return visual line height of logical row IDX in ROWS.
Pure O(1) arithmetic supporting bidirectional line-budget packing.
LAYOUT is `thread', `two-line', or `single-line'.  Row 0 has no
leading separator; subsequent rows add a single inter-entry or
intra-thread separator on graphic frames.  TTY (`graphic-p' nil)
always yields integer line heights with zero padding."
  (let* ((row (aref rows idx))
         (depth (aref row 1))
         (collapsed (/= (logand (aref row 2) nnus-tflag-collapsed) 0))
         (ep (if (and graphic-p (numberp entry-pad) (> entry-pad 0))
                 entry-pad
               0))
         (ip (if (and graphic-p (numberp inner-pad) (> inner-pad 0))
                 inner-pad
               0))
         (sep (if (= idx 0)
                  0
                (if (and (eq layout 'thread) (> depth 0)) ip ep))))
    (pcase layout
      ('two-line (+ 2 sep))
      ('single-line (+ 1 sep))
      (_
       (let ((base (if (and (= depth 0) (not collapsed)) 2 1)))
         (+ base sep))))))

(defun nnus-summary-format--emit-one-entry
    (b rows idx gidx ctx leading-w)
  "Emit row IDX of ROWS (global GIDX) with padding into builder B.
CTX supplies layout context and LEADING-W sets leading column width.
Returns span vector `[BEG END INTERACT CONTENT-COL VIS-H LINES]'."
  (let* ((row (aref rows idx))
         (depth (aref row 1))
         (layout (plist-get ctx :layout))
         (graphic-p (plist-get ctx :graphic-p))
         (ep (or (plist-get ctx :entry-padding) 0.5))
         (ip (or (plist-get ctx :inner-padding) 0))
         (vis-h (nnus-summary-format-row-height
                 rows idx layout graphic-p ep ip))
         (beg (nth 2 b))
         (sep-pad (when (and graphic-p (> idx 0))
                    (if (and (eq layout 'thread) (> depth 0)) ip ep))))
    (nnus-render-emit-pad-line #'nnus-render-seg-emit b sep-pad)
    (let ((res (pcase layout
                 ('two-line
                  (nnus-summary-format--format-entry-two-line
                   b row idx gidx ctx leading-w))
                 ('single-line
                  (nnus-summary-format--format-entry-single-line
                   b row idx gidx ctx leading-w))
                 (_
                  (nnus-summary-format--format-entry-thread
                   b row idx gidx ctx leading-w)))))
      (vector beg (nth 2 b) (car res) (+ 3 leading-w)
              vis-h (cdr res)))))

(defun nnus-summary-format--shift-span (sp off)
  "Return span vector SP shifted forward by character offset OFF."
  (if (= off 0)
      sp
    (vector (+ (aref sp 0) off)
            (+ (aref sp 1) off)
            (+ (aref sp 2) off)
            (aref sp 3)
            (aref sp 4)
            (mapcar (lambda (ln)
                      (cons (+ (car ln) off) (+ (cdr ln) off)))
                    (aref sp 5)))))

(defun nnus-summary-format--build-row-cached
    (rows idx gidx ctx leading-w cache)
  "Return `(PROPPED-STRING . REL-SPAN)' for IDX in ROWS using CACHE.
GIDX is the global snapshot index; CTX supplies layout context and
LEADING-W sets the left gutter width."
  (let* ((row (aref rows idx))
         (layout (plist-get ctx :layout))
         (aid (aref row 0))
         (depth (aref row 1))
         (tflags (aref row 2))
         (mflags (aref row 3))
         (xflags (nnus-summary-format--row-xflags row))
         (active-p (eql aid (plist-get ctx :active-aid)))
         (first-p (= idx 0))
         (collapsed (/= (logand tflags nnus-tflag-collapsed) 0))
         (tmeta (when (and (eq layout 'thread) (or (= depth 0) collapsed))
                  (nnus-summary-format--thread-meta-at ctx idx)))
         (ckey (when (hash-table-p cache)
                 (list aid gidx mflags tflags xflags active-p
                       first-p leading-w tmeta)))
         (hit (and ckey (gethash ckey cache))))
    (or hit
        (let* ((rb (nnus-render-make-seg-builder))
               (rel-sp (nnus-summary-format--emit-one-entry
                        rb rows idx gidx ctx leading-w))
               (rstr (nnus-render-seg-build rb))
               (entry (cons rstr rel-sp)))
          (when ckey
            (when (> (hash-table-count cache) 512)
              (clrhash cache))
            (puthash ckey entry cache))
          entry))))

(defun nnus-summary-format--normalize-ctx (ctx)
  "Return CTX augmented with normalized `:width', `:gstyle', and `:now'."
  (append (list :width (max 8 (or (plist-get ctx :width) 80))
                :gstyle (or (plist-get ctx :gstyle)
                            (nnus-render-effective-glyph-style))
                :now (or (plist-get ctx :now) (floor (float-time))))
          ctx))

(defun nnus-summary-format-viewport (ctx)
  "Format the complete `*nnus-summary*' viewport described by CTX.
Returns plist `(:text :row-spans :banner-lines :leading-w)' where
`:text' is a fully propertized string ready for direct insertion."
  (let* ((rows (or (plist-get ctx :rows) []))
         (n (length rows))
         (start-idx (or (plist-get ctx :start-index) 0))
         (full-ctx (nnus-summary-format--normalize-ctx ctx))
         (w (plist-get full-ctx :width))
         (cache (plist-get ctx :row-cache))
         (leading-w (nnus-summary-format--compute-leading-w full-ctx))
         (hdr-b (nnus-render-make-seg-builder))
         (banner-lines (nnus-render-emit-banners
                        #'nnus-render-seg-emit hdr-b
                        (plist-get ctx :banners) w))
         (spans (make-vector n nil))
         (chunks nil)
         (cur-off 0))
    (when (= n 0)
      (nnus-render-emit-empty-notice
       #'nnus-render-seg-emit #'nnus-render-seg-emit-spacer hdr-b
       (or (plist-get ctx :empty-notice)
           '("(no articles in view)" . nil))
       w "(no articles in view)" 'nnus-ui-muted 'nnus-ui-info))
    (when (> (nth 2 hdr-b) 0)
      (let ((pstr (nnus-render-seg-build hdr-b)))
        (push pstr chunks)
        (setq cur-off (length pstr))))
    (dotimes (i n)
      (let* ((entry (nnus-summary-format--build-row-cached
                     rows i (+ start-idx i) full-ctx leading-w cache))
             (rstr (car entry))
             (rel-sp (cdr entry)))
        (push rstr chunks)
        (aset spans i (nnus-summary-format--shift-span rel-sp cur-off))
        (setq cur-off (+ cur-off (length rstr)))))
    (list :text (if chunks (apply #'concat (nreverse chunks)) "")
          :row-spans spans
          :banner-lines banner-lines
          :leading-w leading-w)))

(defun nnus-summary-format-leading-w (ctx)
  "Compute fixed leading status gutter width for Summary CTX."
  (nnus-summary-format--compute-leading-w
   (nnus-summary-format--normalize-ctx ctx)))

(defun nnus-summary-format-row-cached (ctx rel-idx leading-w)
  "Return cached `(TEXT . REL-SPAN)' for REL-IDX in CTX at LEADING-W."
  (let* ((rows (plist-get ctx :rows))
         (start-idx (or (plist-get ctx :start-index) 0))
         (full-ctx (nnus-summary-format--normalize-ctx ctx)))
    (nnus-summary-format--build-row-cached
     rows rel-idx (+ start-idx rel-idx) full-ctx leading-w
     (plist-get ctx :row-cache))))

(defun nnus-summary-format-single-row (ctx rel-idx leading-w)
  "Format only logical row REL-IDX in CTX using fixed LEADING-W.
Returns plist `(:text :span)' with fully propertized `:text' for
O(1) in-place repaint."
  (let* ((rb (nnus-render-make-seg-builder))
         (rows (plist-get ctx :rows))
         (start-idx (or (plist-get ctx :start-index) 0))
         (full-ctx (nnus-summary-format--normalize-ctx ctx))
         (span (nnus-summary-format--emit-one-entry
                rb rows rel-idx (+ start-idx rel-idx)
                full-ctx leading-w)))
    (list :text (nnus-render-seg-build rb)
          :span span)))

(defun nnus-summary-format-header-spec (ctx)
  "Build structured two-zone header-line plist from Summary CTX."
  (let* ((skind (or (plist-get ctx :server-kind) "nntp"))
         (gkind (plist-get ctx :group-kind))
         (search-p (or (eql gkind 3)
                       (equal skind "search")
                       (and (stringp (plist-get ctx :search-query))
                            (not (string-empty-p
                                  (plist-get ctx :search-query))))))
         (closed-p (plist-get ctx :closed))
         (plugged-p (plist-get ctx :plugged))
         (syncing-p (plist-get ctx :syncing))
         (last-sync (plist-get ctx :last-sync))
         (now (or (plist-get ctx :now) (floor (float-time))))
         (act-lbl "Update:")
         (act-val
          (cond
           (closed-p "Closed")
           ((not plugged-p) "Offline")
           (syncing-p "Updating…")
           ((and (integerp last-sync) (> last-sync 0))
            (nnus-render-format-date last-sync 'relative nil now))
           (t "Ready")))
         (act-face
          (cond
           (closed-p 'nnus-ui-muted)
           ((not plugged-p) 'nnus-ui-warning)
           (syncing-p 'nnus-ui-info)
           (t 'nnus-header-line-action-value)))
         (info-lbl
          (cond
           (search-p "Query:")
           ((eql gkind 2) "Feed:")
           ((eql gkind 6) "Archive:")
           ((memq gkind '(4 5)) "View:")
           ((equal skind "imap") "Mailbox:")
           ((equal skind "maildir") "Maildir:")
           (t "Group:")))
         (info-val (if search-p
                       (or (plist-get ctx :search-query)
                           (plist-get ctx :group-name)
                           "search")
                     (or (plist-get ctx :group-name) "nnus")))
         (extras nil)
         (wb-fail (or (plist-get ctx :writeback-failed) 0))
         (wb-pend (or (plist-get ctx :writeback-pending) 0))
         (partial (plist-get ctx :search-partial))
         (unidx (or (plist-get ctx :search-unindexed) 0))
         (lim-d (or (plist-get ctx :limit-depth) 0))
         (lim-l (or (plist-get ctx :limit-label) ""))
         (pend-new (or (plist-get ctx :pending-new) 0))
         (proc-n (or (plist-get ctx :process-count) 0))
         (sym-arg (plist-get ctx :symbolic-arg))
         (sort-l (or (plist-get ctx :sort-label) "")))
    (when (> wb-fail 0)
      (push (list 2 (format "writeback: %d failed!" wb-fail)
                  'nnus-summary-badge-error)
            extras))
    (when (and partial (> unidx 0))
      (push (list 3 (format "partial: %d" unidx) 'nnus-ui-warning)
            extras))
    (when (> lim-d 0)
      (push (list 4
                  (if (string-empty-p lim-l)
                      (format "lim:%d" lim-d)
                    (format "lim:%d %s" lim-d lim-l))
                  'nnus-ui-warning)
            extras))
    (when (> wb-pend 0)
      (push (list 5 (format "writeback: %d pending" wb-pend)
                  'nnus-ui-warning)
            extras))
    (when (> pend-new 0)
      (push (list 6 (format "+%d new" pend-new) 'nnus-summary-pending)
            extras))
    (when (> proc-n 0)
      (push (list 8 (format "#%d" proc-n) 'nnus-ui-attention) extras))
    (when (characterp sym-arg)
      (push (list 9 (format "[sym:%c]" sym-arg) 'nnus-ui-info) extras))
    (when (plist-get ctx :read-only)
      (push (list 10 "read-only" 'nnus-ui-muted) extras))
    (when (plist-get ctx :ephemeral)
      (push (list 12 "ephemeral" 'nnus-ui-muted) extras))
    (when (and (eq (plist-get ctx :layout-mode) 'flat)
               (not search-p)
               (not (eql gkind 2)))
      (push (list 15 "flat" 'nnus-ui-muted) extras))
    (when (not (string-empty-p sort-l))
      (push (list 18 (format "sort:%s" sort-l) 'nnus-ui-muted) extras))
    (list :action-label (if (or closed-p (not plugged-p) syncing-p)
                            ""
                          act-lbl)
          :action-value act-val
          :action-face act-face
          :info-label info-lbl
          :info-value info-val
          :extras (nreverse extras)
          :unread (unless (memq gkind '(4 5))
                    (plist-get ctx :unread))
          :shown (or (plist-get ctx :total) 0))))

(provide 'nnus-summary-format)
;;; nnus-summary-format.el ends here
