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

;;;; Field Sanitization and Row Extractors

(defun nnus-summary-format--sanitize (str)
  "Normalize control characters in STR to single spaces."
  (if (and (stringp str)
           (string-match-p "[\000-\037\177]" str))
      (string-trim
       (replace-regexp-in-string "[\000-\037\177]+" " " str))
    (if (stringp str) (string-trim str) "")))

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
  (let ((clean (nnus-summary-format--sanitize raw)))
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

(defun nnus-summary-format--compose-face (face extra-bg)
  "Combine FACE with optional EXTRA-BG surface tint face."
  (cond
   ((null extra-bg) face)
   ((listp face) (append face (list extra-bg)))
   (t (list face extra-bg))))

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
  (let* ((base (nnus-render-format-guide guide style nil))
         (loose-mask (logior nnus-tflag-subject-fallback
                             nnus-tflag-cycle-broken
                             nnus-tflag-refs-inconsistent
                             nnus-tflag-provisional-parent))
         (loose-p (/= (logand tflags loose-mask) 0))
         (styled
          (if (and loose-p (not (string-empty-p base)))
              (if ascii-p
                  (replace-regexp-in-string
                   "[+`]-" (if (/= (logand tflags
                                           nnus-tflag-last-child)
                                   0)
                               "`~"
                             ":~")
                   base t t)
                (replace-regexp-in-string
                 "[├└]─" (if (/= (logand tflags
                                         nnus-tflag-last-child)
                                 0)
                             "╰┈"
                           "┆┈")
                 base t t))
            base))
         (out (if (or (string-empty-p styled)
                      (string-suffix-p " " styled))
                  styled
                (concat styled " "))))
    (if (<= (string-width out) max-w)
        out
      (let* ((last-p (/= (logand tflags nnus-tflag-last-child) 0))
             (hidden (max 1 (- depth 2)))
             (tail (cond
                    (ascii-p (if last-p "`- " "+- "))
                    (loose-p (if last-p "╰┈ " "┆┈ "))
                    (t (if last-p "└─ " "├─ "))))
             (pfx (if ascii-p
                      (format "| ..[%d]%s" hidden tail)
                    (format "│ …[%d]%s" hidden tail))))
        (if (<= (string-width pfx) max-w)
            pfx
          (nnus-render-fit-width tail (max 2 max-w) ascii-p))))))

(defun nnus-summary-format--author-display (row recips ctx ascii-p)
  "Format author display string for ROW with RECIPS, CTX, and ASCII-P.
Handles `→ To/Newsgroups' for self-authored or archive messages and
`» › ᶜ ≡' recipient relationship prefixes."
  (let* ((raw-from (nnus-summary-format--sanitize (aref row 6)))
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
      (concat arrow (nnus-summary-format--sanitize ngs)))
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
                (if ascii-p "c " "ᶜ "))
               ((and (stringp list-id) (not (string-empty-p list-id)))
                (if ascii-p "= " "≡ "))
               (t ""))))
        (concat rel base))))))

;;;; Segment Builder Helper (Zero Allocation Buffer Painting)

(defun nnus-summary-format--make-builder ()
  "Create a mutable `(PARTS SEGS . OFFSET)' line builder."
  (list nil nil 0))

(defun nnus-summary-format--emit (b str props)
  "Append STR with text PROPS to builder B."
  (when (> (length str) 0)
    (let* ((pos (nth 2 b))
           (end (+ pos (length str))))
      (push str (nth 0 b))
      (push (list pos end props) (nth 1 b))
      (setf (nth 2 b) end))))

(defun nnus-summary-format--emit-spacer (b spacer-str props)
  "Append SPACER-STR to builder B, keeping its `:display' plus PROPS."
  (let* ((disp (get-text-property 0 'display spacer-str))
         (full (append (list 'display disp) props)))
    (nnus-summary-format--emit b " " full)))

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
               (face (nnus-summary-format--compose-face
                      (nnus-render-glyph-face (cdr pair) key gstyle)
                      bg-face))
               (g (nnus-render-glyph key tbl))
               (col (if (eq slot-align 'fixed)
                        (- content-col 1 (* 2 (- slot-count idx)))
                      (- content-col 1 (* 2 (- m k)))))
               (eff-col (max 2 (if graphic-p (+ col 0.3) col))))
          (nnus-summary-format--emit-spacer
           b (nnus-render-align-spacer eff-col)
           (append (list 'face (or bg-face 'default)) row-props))
          (nnus-summary-format--emit
           b g (append (list 'face face) row-props))
          (setq k (1+ k))))
      (ignore leading-w)
      (nnus-summary-format--emit-spacer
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
         (cface (nnus-summary-format--compose-face
                 (if (> u 0)
                     'nnus-summary-thread-count-unread
                   'nnus-summary-thread-count)
                 bg-face))
         (bw (nnus-summary-format--count-badge-width
              meta collapsed-p ascii-p))
         (col (max 2 (- content-col 1 bw))))
    (nnus-summary-format--emit-spacer
     b (nnus-render-align-spacer col)
     (append (list 'face (or bg-face 'default)) row-props))
    (when collapsed-p
      (let* ((fg (if ascii-p "[+]" (nnus-render-glyph
                                    'thread-folded tbl)))
             (ff (nnus-summary-format--compose-face
                  (nnus-render-glyph-face
                   'nnus-ui-muted 'thread-folded gstyle)
                  bg-face)))
        (nnus-summary-format--emit
         b fg (append (list 'face ff) row-props)))
      (when tick
        (let* ((tg (nnus-render-glyph 'ticked tbl))
               (tf (nnus-summary-format--compose-face
                    (nnus-render-glyph-face
                     'nnus-summary-ticked 'ticked gstyle)
                    bg-face)))
          (nnus-summary-format--emit
           b tg (append (list 'face tf) row-props)))))
    (nnus-summary-format--emit
     b (concat u-str "/" t-str)
     (append (list 'face cface) row-props))
    (ignore graphic-p)
    (nnus-summary-format--emit-spacer
     b (nnus-render-align-spacer content-col)
     (append (list 'face (or bg-face 'default)) row-props))))

(defun nnus-summary-format--emit-content-slots
    (b content gstyle tbl row-props bg-face max-badge-w ascii-p)
  "Emit inline CONTENT slots and micro-badge into B.
GSTYLE, TBL, ROW-PROPS, BG-FACE, MAX-BADGE-W, and ASCII-P control
glyph lookup, face composition, and micro-badge truncation."
  (let ((pairs (car content))
        (badge (cdr content)))
    (when (or pairs badge)
      (nnus-summary-format--emit
       b " " (append (list 'face (or bg-face 'default)) row-props)))
    (dolist (p pairs)
      (let* ((key (car p))
             (g (nnus-render-glyph key tbl))
             (face (nnus-summary-format--compose-face
                    (nnus-render-glyph-face (cdr p) key gstyle)
                    bg-face)))
        (nnus-summary-format--emit
         b g (append (list 'face face) row-props))
        (nnus-summary-format--emit
         b " " (append (list 'face (or bg-face 'default))
                       row-props))))
    (when badge
      (let ((txt (nnus-summary-format--format-micro-badge
                  (car badge) max-badge-w ascii-p))
            (bf (nnus-summary-format--compose-face
                 (cdr badge) bg-face)))
        (nnus-summary-format--emit
         b txt (append (list 'face bf) row-props))))))

(defun nnus-summary-format--content-slots-width
    (content max-badge-w)
  "Return column width of CONTENT slots capped by MAX-BADGE-W."
  (let ((pairs (car content))
        (badge (cdr content)))
    (if (and (null pairs) (null badge))
        0
      (+ 1
         (* 2 (length pairs))
         (if badge (min max-badge-w (string-width (car badge))) 0)))))

;;;; Right-Docked Optional Groups Priority Packing

(defun nnus-summary-format--pack-right-groups
    (groups max-right-w)
  "Drop lowest-priority optional GROUPS until total width `<= MAX-RIGHT-W'.
Each element of GROUPS is `(ORDER PRIORITY TEXT FACE)'.  Items with
`PRIORITY = 100' (date) are never dropped.  Returns `(KEPT . WIDTH)'
ordered by ascending `ORDER'."
  (let ((active nil)
        (total-w 0)
        (cnt 0))
    (dolist (g groups)
      (let ((txt (nth 2 g)))
        (unless (string-empty-p txt)
          (let ((gw (string-width txt)))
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
    (let ((kept (mapcar #'cdr active)))
      (cons kept total-w))))

(defun nnus-summary-format--emit-right-groups
    (b packed row-props bg-face)
  "Emit right-docked PACKED `(GROUPS . WIDTH)' into B with ROW-PROPS.
BG-FACE applies optional graphic surface tinting."
  (let ((groups (car packed))
        (rw (cdr packed))
        (first t))
    (if (> rw 0)
        (progn
          (nnus-summary-format--emit-spacer
           b (nnus-render-align-right-spacer (+ 2 rw))
           (append (list 'face (or bg-face 'default)) row-props))
          (dolist (g groups)
            (unless first
              (nnus-summary-format--emit
               b "  " (append (list 'face (or bg-face 'default))
                              row-props)))
            (setq first nil)
            (nnus-summary-format--emit
             b (nth 2 g)
             (append (list 'face (nnus-summary-format--compose-face
                                  (nth 3 g) bg-face))
                     row-props))))
      (nnus-summary-format--emit-spacer
       b (nnus-render-align-right-spacer 2)
       (append (list 'face (or bg-face 'default)) row-props))))
  (nnus-summary-format--emit
   b " " (append (list 'face (or bg-face 'default)) row-props))
  (nnus-summary-format--emit b " " '(face default read-only t
                                          front-sticky t))
  (nnus-summary-format--emit b "\n" '(read-only t front-sticky t)))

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
      (nnus-summary-format--emit
       b (nnus-render-glyph 'active-bar tbl)
       (append (list 'face (nnus-render-glyph-face
                            'nnus-summary-active-bar
                            'active-bar gstyle))
               row-props))
    (nnus-summary-format--emit
     b " " (append '(face default) row-props)))
  (nnus-summary-format--emit
   b " " (append (list 'face (or bg-face 'default)) row-props)))

(defun nnus-summary-format--format-entry-thread
    (b row idx gidx ctx leading-w)
  "Format ROW at IDX (global GIDX) in `thread' layout into B.
CTX supplies viewport context and LEADING-W sets the left gutter.
Returns `(INTERACT-POS . INTERACT-LINES)'."
  (let* ((aid (aref row 0))
         (depth (aref row 1))
         (tflags (aref row 2))
         (mflags (aref row 3))
         (score (aref row 8))
         (collapsed (/= (logand tflags nnus-tflag-collapsed) 0))
         (w (plist-get ctx :width))
         (content-col (+ 3 leading-w))
         (gstyle (plist-get ctx :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (graphic-p (plist-get ctx :graphic-p))
         (tbl (nnus-render-glyph-table gstyle))
         (active-p (eql aid (plist-get ctx :active-aid)))
         (slot-align (or (plist-get ctx :slot-align) 'compact))
         (skind (plist-get ctx :server-kind))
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
         (undated-p (nth 2 dcell))
         (bg-face (cond
                   ((not graphic-p) nil)
                   (active-p 'nnus-summary-active)
                   (undated-p 'nnus-summary-undated)
                   (t nil)))
         (row-props (list 'nnus-aid aid 'nnus-index gidx
                          'nnus-mflags mflags 'nnus-tflags tflags
                          'read-only t 'front-sticky t))
         (raw-subj (nnus-summary-format--sanitize (aref row 7)))
         (empty-subj (string-empty-p raw-subj))
         (subj (if empty-subj "(no subject)" raw-subj))
         (sface (if empty-subj
                    'nnus-summary-dormant
                  (nnus-summary-format--subject-face mflags score)))
         (content (nnus-summary-format--content-slots
                   row rev-info gstyle))
         (lbl-max (if (> w 86) 24 16))
         (lbl-txt (if labels
                      (nnus-render-format-labels labels lbl-max ascii-p)
                    ""))
         (size-txt (nnus-render-format-bytes
                    (nnus-summary-format--row-bytes row)))
         (orig-max (if (> w 86) 18 14))
         (orig-txt (nnus-summary-format--origin-text
                    orig orig-max ascii-p))
         (right-cand (list (list 0 -1 lbl-txt 'nnus-summary-label)
                           (list 1 10 size-txt 'nnus-ui-muted)
                           (list 2 100 (nth 0 dcell) (nth 1 dcell))))
         (inner-avail (max 16 (- w content-col 2)))
         (interact-pos 0)
         (interact-lines nil))
    (cond
     ;; 1. Collapsed thread or subthread: single interactive row.
     (collapsed
      (let* ((lbeg (nth 2 b))
             (meta (nnus-summary-format--thread-meta-at ctx idx))
             (packed (nnus-summary-format--pack-right-groups
                      right-cand (max 10 (- inner-avail 18))))
             (rw (cdr packed))
             (left-avail (max 12 (- inner-avail rw 2)))
             (badge-max (min 34 (max 12 (floor (* 0.45 left-avail)))))
             (cw (nnus-summary-format--content-slots-width
                  content badge-max))
             (subj-w (max 8 (- left-avail cw)))
             (subj-fit (nnus-render-fit-width subj subj-w ascii-p)))
        (nnus-summary-format--emit-gutter
         b active-p tbl gstyle bg-face row-props)
        (nnus-summary-format--emit-count-lead
         b meta t content-col gstyle graphic-p tbl row-props bg-face)
        (setq interact-pos (nth 2 b))
        (nnus-summary-format--emit
         b subj-fit
         (append (list 'face (nnus-summary-format--compose-face
                              sface bg-face)
                       'mouse-face 'highlight)
                 row-props))
        (nnus-summary-format--emit-content-slots
         b content gstyle tbl row-props bg-face badge-max ascii-p)
        (nnus-summary-format--emit-right-groups
         b packed row-props bg-face)
        (push (cons lbeg (1- (nth 2 b))) interact-lines)))
     ;; 2. Uncollapsed root (depth 0): virtual Thread Head + Member row.
     ((= depth 0)
      (let* ((meta (nnus-summary-format--thread-meta-at ctx idx))
             (h-unread (> (aref meta 0) 0))
             (h-face (if empty-subj
                         'nnus-summary-dormant
                       (if h-unread
                           'nnus-summary-thread-unread
                         'nnus-summary-thread-read)))
             (h-right (if (string-empty-p orig-txt)
                          (cons nil 0)
                        (nnus-summary-format--pack-right-groups
                         (list (list 0 5 orig-txt 'nnus-summary-origin))
                         (max 8 (- inner-avail 16)))))
             (h-subj-w (max 10 (- inner-avail (cdr h-right) 2)))
             (h-subj (nnus-render-fit-width subj h-subj-w ascii-p)))
        ;; Line 1: virtual Thread Head (no active bar, no focus tint).
        (nnus-summary-format--emit-gutter
         b nil tbl gstyle nil row-props)
        (nnus-summary-format--emit-count-lead
         b meta nil content-col gstyle graphic-p tbl row-props nil)
        (nnus-summary-format--emit
         b h-subj (append (list 'face h-face 'mouse-face 'highlight)
                          row-props))
        (nnus-summary-format--emit-right-groups
         b h-right row-props nil))
      ;; Line 2: first member row (interactive).
      (let* ((lbeg (nth 2 b))
             (slots (nnus-summary-format--status-slots row skind))
             (packed (nnus-summary-format--pack-right-groups
                      right-cand (max 10 (- inner-avail 16))))
             (rw (cdr packed))
             (left-avail (max 12 (- inner-avail rw 2)))
             (badge-max (min 34 (max 12 (floor (* 0.45 left-avail)))))
             (cw (nnus-summary-format--content-slots-width
                  content badge-max))
             (auth (nnus-summary-format--author-display
                    row recips ctx ascii-p))
             (aface (nnus-summary-format--author-face mflags))
             (auth-fit (nnus-render-fit-width
                        auth (max 10 (- left-avail cw)) ascii-p)))
        (nnus-summary-format--emit-gutter
         b active-p tbl gstyle bg-face row-props)
        (nnus-summary-format--emit-leading-slots
         b slots leading-w content-col slot-align gstyle graphic-p
         tbl row-props bg-face)
        (setq interact-pos (nth 2 b))
        (nnus-summary-format--emit
         b auth-fit
         (append (list 'face (nnus-summary-format--compose-face
                              aface bg-face)
                       'mouse-face 'highlight)
                 row-props))
        (nnus-summary-format--emit-content-slots
         b content gstyle tbl row-props bg-face badge-max ascii-p)
        (nnus-summary-format--emit-right-groups
         b packed row-props bg-face)
        (push (cons lbeg (1- (nth 2 b))) interact-lines)))
     ;; 3. Child member row (depth > 0).
     (t
      (let* ((lbeg (nth 2 b))
             (slots (nnus-summary-format--status-slots row skind))
             (guide (or (nnus-summary-format--vec-at
                         (plist-get ctx :guides) idx)
                        ""))
             (packed (nnus-summary-format--pack-right-groups
                      right-cand (max 10 (- inner-avail 18))))
             (rw (cdr packed))
             (left-avail (max 14 (- inner-avail rw 2)))
             (badge-max (min 34 (max 12 (floor (* 0.45 left-avail)))))
             (cw (nnus-summary-format--content-slots-width
                  content badge-max))
             (tree-cap (max 4 (min (floor (* 0.42 left-avail))
                                   (- left-avail cw 14))))
             (gstr (nnus-summary-format--compress-guide
                    guide depth tflags tree-cap
                    (plist-get ctx :guide-style) ascii-p))
             (gw (string-width gstr))
             (rem-left (max 10 (- left-avail gw cw)))
             (auth (nnus-summary-format--author-display
                    row recips ctx ascii-p))
             (aface (nnus-summary-format--author-face mflags))
             (xflags (nnus-summary-format--row-xflags row))
             (subj-chg (/= (logand xflags
                                   nnus-xflag-subject-changed)
                           0))
             (auth-w (if subj-chg
                         (min rem-left
                              (max 12 (min 24 (string-width auth))))
                       rem-left))
             (auth-fit (nnus-render-fit-width auth auth-w ascii-p))
             (after-auth (- rem-left (string-width auth-fit)))
             (chg-sep (if ascii-p " -- " " — "))
             (chg-txt
              (when (and subj-chg (>= after-auth 10))
                (nnus-render-fit-width
                 subj (- after-auth (string-width chg-sep)) ascii-p))))
        (nnus-summary-format--emit-gutter
         b active-p tbl gstyle bg-face row-props)
        (nnus-summary-format--emit-leading-slots
         b slots leading-w content-col slot-align gstyle graphic-p
         tbl row-props bg-face)
        (when (> (length gstr) 0)
          (nnus-summary-format--emit
           b gstr
           (append (list 'face (nnus-summary-format--compose-face
                                'nnus-summary-tree bg-face))
                   row-props)))
        (setq interact-pos (nth 2 b))
        (nnus-summary-format--emit
         b auth-fit
         (append (list 'face (nnus-summary-format--compose-face
                              aface bg-face)
                       'mouse-face 'highlight)
                 row-props))
        (when chg-txt
          (nnus-summary-format--emit
           b chg-sep
           (append (list 'face (nnus-summary-format--compose-face
                                'nnus-ui-muted bg-face))
                   row-props))
          (nnus-summary-format--emit
           b chg-txt
           (append (list 'face (nnus-summary-format--compose-face
                                sface bg-face))
                   row-props)))
        (nnus-summary-format--emit-content-slots
         b content gstyle tbl row-props bg-face badge-max ascii-p)
        (nnus-summary-format--emit-right-groups
         b packed row-props bg-face)
        (push (cons lbeg (1- (nth 2 b))) interact-lines))))
    (cons interact-pos (nreverse interact-lines))))

(defun nnus-summary-format--format-entry-two-line
    (b row idx gidx ctx leading-w)
  "Format ROW at IDX (global GIDX) as a `two-line' card into B.
CTX supplies viewport context and LEADING-W sets the left gutter."
  (let* ((aid (aref row 0))
         (tflags (aref row 2))
         (mflags (aref row 3))
         (score (aref row 8))
         (w (plist-get ctx :width))
         (content-col (+ 3 leading-w))
         (gstyle (plist-get ctx :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (graphic-p (plist-get ctx :graphic-p))
         (tbl (nnus-render-glyph-table gstyle))
         (active-p (eql aid (plist-get ctx :active-aid)))
         (slot-align (or (plist-get ctx :slot-align) 'compact))
         (skind (plist-get ctx :server-kind))
         (slots (nnus-summary-format--status-slots row skind))
         (top-slots (vector (aref slots 2) (aref slots 3)))
         (bot-slots (vector (aref slots 0) (aref slots 1)))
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
         (rsv (nnus-summary-format--vec-at
               (plist-get ctx :rsv) idx))
         (dcell (nnus-summary-format--date-cell row upd-ts ctx))
         (undated-p (nth 2 dcell))
         (bg-face (cond
                   ((not graphic-p) nil)
                   (active-p 'nnus-summary-active)
                   (undated-p 'nnus-summary-undated)
                   (t nil)))
         (row-props (list 'nnus-aid aid 'nnus-index gidx
                          'nnus-mflags mflags 'nnus-tflags tflags
                          'read-only t 'front-sticky t))
         (raw-subj (nnus-summary-format--sanitize (aref row 7)))
         (empty-subj (string-empty-p raw-subj))
         (subj (if empty-subj "(no subject)" raw-subj))
         (sface (if empty-subj
                    'nnus-summary-dormant
                  (nnus-summary-format--subject-face mflags score)))
         (inner-avail (max 16 (- w content-col 2)))
         (orig-max (if (> w 86) 18 14))
         (orig-txt (nnus-summary-format--origin-text
                    orig orig-max ascii-p))
         (lbl-max (if (> w 86) 24 16))
         (lbl-txt (if labels
                      (nnus-render-format-labels labels lbl-max ascii-p)
                    ""))
         (r1 (nnus-summary-format--pack-right-groups
              (list (list 0 5 orig-txt 'nnus-summary-origin)
                    (list 1 -1 lbl-txt 'nnus-summary-label))
              (max 0 (- inner-avail 20))))
         (s-fit (nnus-render-fit-width
                 subj (max 10 (- inner-avail (cdr r1) 2)) ascii-p))
         (l1-beg (nth 2 b))
         (interact-pos 0)
         (interact-lines nil))
    ;; Card line 1: [Action, Status] Subject ... [origin] [labels]
    (nnus-summary-format--emit-gutter
     b active-p tbl gstyle bg-face row-props)
    (nnus-summary-format--emit-leading-slots
     b top-slots leading-w content-col slot-align gstyle graphic-p
     tbl row-props bg-face)
    (setq interact-pos (nth 2 b))
    (nnus-summary-format--emit
     b s-fit (append (list 'face (nnus-summary-format--compose-face
                                  sface bg-face)
                           'mouse-face 'highlight)
                     row-props))
    (nnus-summary-format--emit-right-groups b r1 row-props bg-face)
    (push (cons l1-beg (1- (nth 2 b))) interact-lines)
    ;; Card line 2: [Attention, Residency] Author [· note] [slots] ... [size] Date
    (let* ((l2-beg (nth 2 b))
           (size-txt (nnus-render-format-bytes
                      (nnus-summary-format--row-bytes row)))
           (r2 (nnus-summary-format--pack-right-groups
                (list (list 0 10 size-txt 'nnus-ui-muted)
                      (list 1 100 (nth 0 dcell) (nth 1 dcell)))
                (max 10 (- inner-avail 14))))
           (left-avail (max 12 (- inner-avail (cdr r2) 2)))
           (content (nnus-summary-format--content-slots
                     row rev-info gstyle))
           (badge-max (min 34 (max 12 (floor (* 0.45 left-avail)))))
           (cw (nnus-summary-format--content-slots-width
                content badge-max))
           (rem-left (max 10 (- left-avail cw)))
           (auth (nnus-summary-format--author-display
                  row recips ctx ascii-p))
           (aface (nnus-summary-format--author-face mflags))
           (url (and (listp recips) (plist-get recips :url)))
           (note-raw
            (cond
             ((and (integerp rsv) (> rsv 0))
              (format "BM25 %d%%" rsv))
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
                  (nnus-render-truncate-middle
                   note-raw note-avail ascii-p)
                (nnus-render-fit-width note-raw note-avail ascii-p)))))
      (nnus-summary-format--emit-gutter
       b active-p tbl gstyle bg-face row-props)
      (nnus-summary-format--emit-leading-slots
       b bot-slots leading-w content-col slot-align gstyle graphic-p
       tbl row-props bg-face)
      (nnus-summary-format--emit
       b auth-fit
       (append (list 'face (nnus-summary-format--compose-face
                            aface bg-face))
               row-props))
      (when note-fit
        (nnus-summary-format--emit
         b (if ascii-p " | " " · ")
         (append (list 'face (nnus-summary-format--compose-face
                              'nnus-ui-muted bg-face))
                 row-props))
        (nnus-summary-format--emit
         b note-fit
         (append (list 'face (nnus-summary-format--compose-face
                              'nnus-summary-origin bg-face))
                 row-props)))
      (nnus-summary-format--emit-content-slots
       b content gstyle tbl row-props bg-face badge-max ascii-p)
      (nnus-summary-format--emit-right-groups b r2 row-props bg-face)
      (push (cons l2-beg (1- (nth 2 b))) interact-lines))
    (cons interact-pos (nreverse interact-lines))))

(defun nnus-summary-format--format-entry-single-line
    (b row idx gidx ctx leading-w)
  "Format ROW at IDX (global GIDX) as a `single-line' row into B.
CTX supplies viewport context and LEADING-W sets the left gutter."
  (let* ((aid (aref row 0))
         (tflags (aref row 2))
         (mflags (aref row 3))
         (score (aref row 8))
         (w (plist-get ctx :width))
         (content-col (+ 3 leading-w))
         (gstyle (plist-get ctx :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (graphic-p (plist-get ctx :graphic-p))
         (tbl (nnus-render-glyph-table gstyle))
         (active-p (eql aid (plist-get ctx :active-aid)))
         (slot-align (or (plist-get ctx :slot-align) 'compact))
         (skind (plist-get ctx :server-kind))
         (slots (nnus-summary-format--status-slots row skind))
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
         (undated-p (nth 2 dcell))
         (bg-face (cond
                   ((not graphic-p) nil)
                   (active-p 'nnus-summary-active)
                   (undated-p 'nnus-summary-undated)
                   (t nil)))
         (row-props (list 'nnus-aid aid 'nnus-index gidx
                          'nnus-mflags mflags 'nnus-tflags tflags
                          'read-only t 'front-sticky t))
         (raw-subj (nnus-summary-format--sanitize (aref row 7)))
         (empty-subj (string-empty-p raw-subj))
         (subj (if empty-subj "(no subject)" raw-subj))
         (sface (if empty-subj
                    'nnus-summary-dormant
                  (nnus-summary-format--subject-face mflags score)))
         (inner-avail (max 16 (- w content-col 2)))
         (subj-floor (if (>= w 100) 34 22))
         (auth-max (if (> w 86) 18 14))
         (orig-max (if (> w 86) 18 14))
         (lbl-max (if (> w 86) 24 16))
         (auth-txt (nnus-render-fit-width
                    (nnus-summary-format--author-display
                     row recips ctx ascii-p)
                    auth-max ascii-p))
         (aface (nnus-summary-format--author-face mflags))
         (orig-txt (nnus-summary-format--origin-text
                    orig orig-max ascii-p))
         (lbl-txt (if labels
                      (nnus-render-format-labels labels lbl-max ascii-p)
                    ""))
         (size-txt (nnus-render-format-bytes
                    (nnus-summary-format--row-bytes row)))
         (packed (nnus-summary-format--pack-right-groups
                  (list (list 0 -1 lbl-txt 'nnus-summary-label)
                        (list 1 5 orig-txt 'nnus-summary-origin)
                        (list 2 10 size-txt 'nnus-ui-muted)
                        (list 3 20 auth-txt aface)
                        (list 4 100 (nth 0 dcell) (nth 1 dcell)))
                  (max 10 (- inner-avail subj-floor 2))))
         (left-avail (max 10 (- inner-avail (cdr packed) 2)))
         (content (nnus-summary-format--content-slots
                   row rev-info gstyle))
         (badge-max (min 34 (max 12 (floor (* 0.45 left-avail)))))
         (cw (nnus-summary-format--content-slots-width
              content badge-max))
         (subj-fit (nnus-render-fit-width
                    subj (max 8 (- left-avail cw)) ascii-p))
         (lbeg (nth 2 b))
         (interact-pos 0))
    (nnus-summary-format--emit-gutter
     b active-p tbl gstyle bg-face row-props)
    (nnus-summary-format--emit-leading-slots
     b slots leading-w content-col slot-align gstyle graphic-p
     tbl row-props bg-face)
    (setq interact-pos (nth 2 b))
    (nnus-summary-format--emit
     b subj-fit
     (append (list 'face (nnus-summary-format--compose-face
                          sface bg-face)
                   'mouse-face 'highlight)
             row-props))
    (nnus-summary-format--emit-content-slots
     b content gstyle tbl row-props bg-face badge-max ascii-p)
    (nnus-summary-format--emit-right-groups
     b packed row-props bg-face)
    (cons interact-pos (list (cons lbeg (1- (nth 2 b)))))))

;;;; Padding, Banners, and Public Entry Points

(defun nnus-summary-format--emit-pad-line (b height)
  "Emit a standalone GUI vertical padding line of HEIGHT into B."
  (when (and (numberp height) (> height 0))
    (nnus-summary-format--emit
     b "\n" (list 'line-height height 'read-only t 'front-sticky t))))

(defun nnus-summary-format--emit-banners (b banners width)
  "Emit soft-wrapped BANNERS into builder B within WIDTH columns.
Returns the number of rendered visual banner lines."
  (let ((lines-out 0)
        (inner (max 16 (- width 4))))
    (dolist (bn banners)
      (let* ((kind (car bn))
             (txt (cdr bn))
             (face (if (eq kind 'error)
                       'nnus-summary-banner-error
                     'nnus-summary-banner-warning))
             (wrapped (split-string (nnus-wrap-text txt inner) "\n")))
        (dolist (line wrapped)
          (let ((pad (max 0 (- inner (string-width line)))))
            (nnus-summary-format--emit
             b " " '(face default read-only t front-sticky t))
            (nnus-summary-format--emit
             b (concat " " line (make-string (1+ pad) ?\s))
             (list 'face face 'read-only t 'front-sticky t))
            (nnus-summary-format--emit
             b " " '(face default read-only t front-sticky t))
            (nnus-summary-format--emit
             b "\n" '(read-only t front-sticky t))
            (setq lines-out (1+ lines-out))))))
    lines-out))

(defun nnus-summary-format--emit-empty-notice (b notice width)
  "Emit soft-wrapped empty-state NOTICE `(TEXT . HINT)' into B.
Wraps text within WIDTH columns."
  (let* ((inner (max 16 (- width 4)))
         (text (or (car notice) "(no articles in view)"))
         (hint (cdr notice))
         (wrapped (split-string (nnus-wrap-text text inner) "\n"))
         (last-idx (1- (length wrapped)))
         (i 0))
    (dolist (line wrapped)
      (let ((can-hint (and (= i last-idx)
                           (stringp hint)
                           (not (string-empty-p hint))
                           (<= (+ (string-width line) 2
                                  (string-width hint))
                               inner))))
        (nnus-summary-format--emit
         b "  " '(face default read-only t front-sticky t))
        (nnus-summary-format--emit
         b line '(face nnus-ui-muted read-only t front-sticky t))
        (when can-hint
          (nnus-summary-format--emit-spacer
           b (nnus-render-align-right-spacer (+ 2 (string-width hint)))
           '(face default read-only t front-sticky t))
          (nnus-summary-format--emit
           b hint '(face nnus-ui-info read-only t front-sticky t)))
        (nnus-summary-format--emit
         b "\n" '(read-only t front-sticky t))
        (when (and (= i last-idx) (not can-hint)
                   (stringp hint) (not (string-empty-p hint)))
          (nnus-summary-format--emit
           b "  " '(face default read-only t front-sticky t))
          (nnus-summary-format--emit
           b (nnus-render-fit-width hint inner)
           '(face nnus-ui-info read-only t front-sticky t))
          (nnus-summary-format--emit
           b "\n" '(read-only t front-sticky t))))
      (setq i (1+ i)))))

(defun nnus-summary-format-row-height
    (rows idx layout graphic-p entry-pad inner-pad)
  "Return visual line height of logical row IDX in ROWS.
Pure O(1) arithmetic supporting bidirectional line-budget packing.
LAYOUT is `thread', `two-line', or `single-line'.  TTY (`graphic-p'
nil) always yields integer line heights with zero padding."
  (let* ((n (length rows))
         (row (aref rows idx))
         (depth (aref row 1))
         (collapsed (/= (logand (aref row 2) nnus-tflag-collapsed) 0))
         (ep (if (and graphic-p (numberp entry-pad) (> entry-pad 0))
                 entry-pad
               0))
         (ip (if (and graphic-p (numberp inner-pad) (> inner-pad 0))
                 inner-pad
               0)))
    (pcase layout
      ('two-line (+ 2 (* 2 ep)))
      ('single-line (+ 1 (* 2 ep)))
      (_
       (let* ((base (if (and (= depth 0) (not collapsed)) 2 1))
              (top-p (if (= depth 0) ep ip))
              (end-p (or (= idx (1- n))
                         (= (aref (aref rows (1+ idx)) 1) 0)))
              (bot-p (if end-p ep 0)))
         (+ base top-p bot-p))))))

(defun nnus-summary-format--emit-one-entry
    (b rows idx gidx ctx leading-w)
  "Emit row IDX of ROWS (global GIDX) with padding into builder B.
CTX supplies layout context and LEADING-W sets leading column width.
Returns span vector `[BEG END INTERACT CONTENT-COL VIS-H LINES]'."
  (let* ((n (length rows))
         (row (aref rows idx))
         (depth (aref row 1))
         (layout (plist-get ctx :layout))
         (graphic-p (plist-get ctx :graphic-p))
         (ep (or (plist-get ctx :entry-padding) 0.2))
         (ip (or (plist-get ctx :inner-padding) 0))
         (vis-h (nnus-summary-format-row-height
                 rows idx layout graphic-p ep ip))
         (beg (nth 2 b))
         (top-pad (when graphic-p
                    (if (and (eq layout 'thread) (> depth 0)) ip ep)))
         (bot-pad (when graphic-p
                    (if (eq layout 'thread)
                        (when (or (= idx (1- n))
                                  (= (aref (aref rows (1+ idx)) 1) 0))
                          ep)
                      ep))))
    (nnus-summary-format--emit-pad-line b top-pad)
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
      (nnus-summary-format--emit-pad-line b bot-pad)
      (vector beg (nth 2 b) (car res) (+ 3 leading-w)
              vis-h (cdr res)))))

(defun nnus-summary-format--build-string (b)
  "Materialize builder B into a single propertized string."
  (let ((str (apply #'concat (nreverse (nth 0 b)))))
    (dolist (seg (nth 1 b))
      (let ((sb (nth 0 seg))
            (se (nth 1 seg)))
        (when (< sb se)
          (set-text-properties sb se (nth 2 seg) str))))
    str))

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
  (let* ((n (length rows))
         (row (aref rows idx))
         (layout (plist-get ctx :layout))
         (aid (aref row 0))
         (depth (aref row 1))
         (tflags (aref row 2))
         (mflags (aref row 3))
         (xflags (nnus-summary-format--row-xflags row))
         (active-p (eql aid (plist-get ctx :active-aid)))
         (end-p (or (= idx (1- n))
                    (= (aref (aref rows (1+ idx)) 1) 0)))
         (collapsed (/= (logand tflags nnus-tflag-collapsed) 0))
         (tmeta (when (and (eq layout 'thread) (or (= depth 0) collapsed))
                  (nnus-summary-format--thread-meta-at ctx idx)))
         (ckey (when (hash-table-p cache)
                 (list aid gidx mflags tflags xflags active-p
                       end-p leading-w tmeta)))
         (hit (and ckey (gethash ckey cache))))
    (or hit
        (let* ((rb (nnus-summary-format--make-builder))
               (rel-sp (nnus-summary-format--emit-one-entry
                        rb rows idx gidx ctx leading-w))
               (rstr (nnus-summary-format--build-string rb))
               (entry (cons rstr rel-sp)))
          (when ckey
            (when (> (hash-table-count cache) 512)
              (clrhash cache))
            (puthash ckey entry cache))
          entry))))

(defun nnus-summary-format-viewport (ctx)
  "Format the complete `*nnus-summary*' viewport described by CTX.
Returns plist `(:text :row-spans :banner-lines :leading-w)' where
`:text' is a fully propertized string ready for direct insertion."
  (let* ((rows (or (plist-get ctx :rows) []))
         (n (length rows))
         (start-idx (or (plist-get ctx :start-index) 0))
         (w (max 36 (or (plist-get ctx :width) 80)))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (cache (plist-get ctx :row-cache))
         (full-ctx (append (list :width w
                                 :gstyle gstyle
                                 :now (or (plist-get ctx :now)
                                          (floor (float-time))))
                           ctx))
         (leading-w (nnus-summary-format--compute-leading-w full-ctx))
         (hdr-b (nnus-summary-format--make-builder))
         (banner-lines (nnus-summary-format--emit-banners
                        hdr-b (plist-get ctx :banners) w))
         (spans (make-vector n nil))
         (chunks nil)
         (cur-off 0))
    (when (= n 0)
      (nnus-summary-format--emit-empty-notice
       hdr-b (or (plist-get ctx :empty-notice)
                 '("(no articles in view)" . nil))
       w))
    (when (> (nth 2 hdr-b) 0)
      (let ((pstr (nnus-summary-format--build-string hdr-b)))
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

(defun nnus-summary-format-single-row (ctx rel-idx leading-w)
  "Format only logical row REL-IDX in CTX using fixed LEADING-W.
Returns plist `(:text :span)' with fully propertized `:text' for
O(1) in-place repaint."
  (let* ((rb (nnus-summary-format--make-builder))
         (rows (plist-get ctx :rows))
         (start-idx (or (plist-get ctx :start-index) 0))
         (w (max 36 (or (plist-get ctx :width) 80)))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (full-ctx (append (list :width w
                                 :gstyle gstyle
                                 :now (or (plist-get ctx :now)
                                          (floor (float-time))))
                           ctx))
         (span (nnus-summary-format--emit-one-entry
                rb rows rel-idx (+ start-idx rel-idx)
                full-ctx leading-w)))
    (list :text (nnus-summary-format--build-string rb)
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
