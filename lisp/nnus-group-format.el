;;; nnus-group-format.el --- Pure Group and Topic layout engine -*- lexical-binding: t; -*-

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

;; Pure functional formatting and geometry engine for `*nnus-group*'
;; and `nnus-topic-mode'.
;;
;; Implements four responsive width tiers (wide single-line with
;; aligned description column, medium single-line, optional two-line
;; rich detail, and automatic narrow-sidebar degradation), flush-right
;; leading status slots tracking indentation depth, orthogonal process
;; and ticked indicators, RFC 6154 Special-Use and nine-protocol icons,
;; duplicate-name `@server' disambiguation, topic folding and subtree
;; rollups sharing a right-docked 5-column unread spine, soft-wrapped
;; diagnostic banners, and structured header-line specifications.
;;
;; Mutates zero buffer state, accesses zero private symbols across
;; modules, and never calls `string-pixel-width' on the render path.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-render)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

;;;; Row Extractors and Sanitizers

(defsubst nnus-group-format--row-server (row)
  "Return optional server name column (index 11) from ROW, or nil."
  (and (> (length row) 11) (aref row 11)))

(defsubst nnus-group-format--row-server-kind (row)
  "Return optional server kind column (index 12) from ROW, or nil."
  (and (> (length row) 12) (aref row 12)))

(defsubst nnus-group-format--row-server-state (row)
  "Return optional server state column (index 13) from ROW, or nil."
  (and (> (length row) 13) (aref row 13)))

(defun nnus-group-format--fit-tag (text max-w ascii-p)
  "Truncate tag TEXT to MAX-W columns, preserving closing brackets.
When ASCII-P is non-nil, uses `~' instead of `…'."
  (let ((w (string-width text)))
    (if (<= w max-w)
        text
      (let* ((bracket (and (string-prefix-p "[" text)
                           (string-suffix-p "]" text)))
             (paren (and (string-prefix-p "(" text)
                         (string-suffix-p ")" text)))
             (close (cond (bracket "]") (paren ")") (t nil))))
        (if (and close (> max-w 3))
            (let* ((ell (if ascii-p "~" "…"))
                   (keep (max 2 (- max-w 2))))
              (concat (truncate-string-to-width text keep) ell close))
          (nnus-render-fit-width text max-w ascii-p))))))

(defun nnus-group-format--fit-name (raw max-w ascii-p)
  "Format group name RAW within MAX-W display columns.
Paths middle-truncate, multi-segment dotted names abbreviate like
Gnus `%g', and plain titles truncate with CJK-safe width.
ASCII-P selects `~' over `…' for ellipsis."
  (let ((clean (nnus-render-sanitize-line raw)))
    (cond
     ((<= (string-width clean) max-w) clean)
     ((string-match-p "/\\|\\.mbox\\|\\.gz" clean)
      (nnus-render-truncate-middle clean max-w ascii-p))
     ((>= (length (split-string clean "\\." nil)) 3)
      (nnus-render-abbreviate-group clean max-w ascii-p))
     (t (nnus-render-fit-width clean max-w ascii-p)))))

(defun nnus-group-format--pad-right (text width)
  "Left-pad TEXT with spaces so its display width reaches WIDTH."
  (let ((gap (- width (string-width text))))
    (if (> gap 0) (concat (make-string gap ?\s) text) text)))

;;;; Semantic Classification, Icons, and Health Predicates

(defun nnus-group-format-row-has-error-p (row &optional health)
  "Return non-nil when group ROW with optional HEALTH carries an alert.
Used for both leading health icons and Topic subtree error rollups."
  (let* ((status (aref row 6))
         (sstate (nnus-group-format--row-server-state row))
         (op-fail (or (and health (plist-get health :oplog_failed)) 0))
         (feed-err (and health (plist-get health :feed_error))))
    (or (> op-fail 0)
        (and (stringp feed-err) (not (string-empty-p feed-err)))
        (member sstate '("error" "denied" "auth_needed"))
        (member status '("x" "j")))))

(defun nnus-group-format--special-role (row special-use)
  "Return RFC 6154 role icon `(KEY . FACE)' for mail ROW, or nil.
Checks explicit SPECIAL-USE attribute first, then standard folder
names case-insensitively."
  (when (= (if (> (length row) 7) (or (aref row 7) 0) 0) 1)
    (let* ((su (and (stringp special-use) (downcase special-use)))
           (nm (downcase (nnus-render-sanitize-line (aref row 5)))))
      (cond
       ((or (equal su "\\inbox") (equal nm "inbox"))
        '(role-inbox . nnus-ui-accent))
       ((or (equal su "\\sent")
            (member nm '("sent" "sent items" "sent mail")))
        '(role-sent . nnus-ui-info))
       ((or (equal su "\\drafts") (equal nm "drafts"))
        '(role-drafts . nnus-ui-info))
       ((or (equal su "\\trash")
            (member nm '("trash" "deleted items")))
        '(role-trash . nnus-ui-muted))
       ((or (equal su "\\junk") (member nm '("junk" "spam")))
        '(role-junk . nnus-ui-warning))
       ((or (equal su "\\archive") (equal nm "archive"))
        '(role-archive . nnus-ui-info))
       ((equal su "\\all")
        '(role-all . nnus-ui-info))
       (t nil)))))

(defun nnus-group-format--icon-spec (row special-use)
  "Return `(GLYPH-KEY . FACE)' for group ROW with SPECIAL-USE."
  (let* ((kind (if (> (length row) 7) (or (aref row 7) 0) 0))
         (skind (nnus-group-format--row-server-kind row))
         (lvl (aref row 1))
         (unr (aref row 2))
         (tot (aref row 4))
         (sstate (nnus-group-format--row-server-state row))
         (role (nnus-group-format--special-role row special-use))
         (pair
          (or role
              (pcase kind
                (0 '(proto-nntp . nnus-group-protocol))
                (1 (cond
                    ((equal skind "imap")
                     '(proto-imap . nnus-group-protocol))
                    ((equal skind "maildir")
                     '(proto-maildir . nnus-ui-positive))
                    (t '(proto-mail . nnus-group-protocol))))
                (2 '(proto-feed . nnus-ui-attention))
                (3 '(proto-search . nnus-ui-accent))
                (4 '(proto-queue . nnus-ui-warning))
                (5 '(proto-drafts . nnus-ui-attention))
                (6 '(proto-archive . nnus-ui-muted))
                (_ '(proto-local . nnus-group-protocol)))))
         (dimmed (or (>= lvl 6)
                     (member sstate '("offline" "denied"))
                     (and (eql unr 0) (eql tot 0)))))
    (cons (car pair) (if dimmed 'nnus-ui-muted (cdr pair)))))

(defun nnus-group-format--mail-p (row)
  "Return non-nil when group ROW belongs to the mail backend family."
  (let ((kind (if (> (length row) 7) (or (aref row 7) 0) 0))
        (skind (nnus-group-format--row-server-kind row)))
    (or (= kind 1)
        (memq kind '(4 5 6))
        (member skind '("imap" "maildir" "local")))))

(defun nnus-group-format--name-face (row)
  "Return semantic priority face for group ROW."
  (let ((lvl (aref row 1))
        (unr (or (aref row 2) 0))
        (tot (or (aref row 4) 0))
        (sstate (nnus-group-format--row-server-state row))
        (mail-p (nnus-group-format--mail-p row)))
    (cond
     ((>= lvl 9) 'nnus-group-killed)
     ((= lvl 8) 'nnus-group-zombie)
     ((>= lvl 6) 'nnus-group-unsubscribed)
     ((member sstate '("offline" "denied")) 'nnus-group-empty)
     (mail-p
      (cond
       ((<= lvl 2)
        (if (> unr 0) 'nnus-group-mail-1 'nnus-group-mail-1-empty))
       ((> unr 0) 'nnus-group-mail-low)
       (t 'nnus-group-mail-low-empty)))
     ((> unr 0)
      (cond
       ((<= lvl 2) 'nnus-group-news-high)
       ((= lvl 3) 'nnus-group-unread)
       (t 'nnus-group-news-low)))
     ((= tot 0) 'nnus-group-empty)
     (t 'nnus-group-read))))

(defun nnus-group-format--leading-slots (row proc-p health max-slots)
  "Return list of up to MAX-SLOTS `(KEY . FACE)' leading icons.
ROW is the group vector, PROC-P indicates session process mark, and
HEALTH is the optional per-group health plist."
  (let* ((status (aref row 6))
         (sstate (nnus-group-format--row-server-state row))
         (op-fail (or (and health (plist-get health :oplog_failed)) 0))
         (op-pend (or (and health (plist-get health :oplog_pending)) 0))
         (feed-err (and health (plist-get health :feed_error)))
         (idle-p (and health (eq (plist-get health :imap_idle) t)))
         (slots nil))
    (when proc-p
      (push '(process . nnus-group-process) slots))
    (cond
     ((> op-fail 0)
      (push '(sync-failed . nnus-group-error) slots))
     ((or (and (stringp feed-err) (not (string-empty-p feed-err)))
          (equal sstate "error")
          (member status '("x" "j")))
      (push '(group-error . nnus-group-error) slots))
     ((equal sstate "denied")
      (push '(server-denied . nnus-group-error) slots))
     ((equal sstate "auth_needed")
      (push '(auth-needed . nnus-ui-warning) slots))
     ((equal sstate "offline")
      (push '(server-offline . nnus-ui-muted) slots))
     ((> op-pend 0)
      (push '(sync-pending . nnus-ui-warning) slots))
     (idle-p
      (push '(imap-idle . nnus-ui-positive) slots)))
    (let ((ordered (nreverse slots)))
      (if (> (length ordered) max-slots)
          (seq-take ordered max-slots)
        ordered))))

(defun nnus-group-format--emit-gutter
    (b active-p tbl gstyle bg-face row-props)
  "Emit 1ch safe-gap (optional active bar) and 1ch left-pad into B.
ACTIVE-P, TBL, GSTYLE, BG-FACE, and ROW-PROPS configure the gutter."
  (if active-p
      (nnus-render-emit
       b (nnus-render-glyph 'active-bar tbl)
       (append (list 'face (nnus-render-glyph-face
                            'nnus-group-active-bar
                            'active-bar gstyle))
               row-props))
    (nnus-render-emit b " " (append '(face default) row-props)))
  (nnus-render-emit
   b " " (append (list 'face (or bg-face 'default)) row-props)))

(defun nnus-group-format--emit-line-end (b bg-face row-props)
  "Close a Group or Topic row in B with optional BG-FACE right-pad.
ROW-PROPS attaches row metadata.  When BG-FACE is non-nil, emits 1ch
tinted right-pad while leaving the outer 1ch safe gap implicit.  When
BG-FACE is nil (including all TTY rows), omits the invisible trailing
space so split TTY panes never touch the `$' truncation column."
  (when bg-face
    (nnus-render-emit
     b " " (append (list 'face bg-face) row-props)))
  (nnus-render-emit b "\n" '(read-only t front-sticky t)))

;;;; Inline Tags, Two-Line Detail, and Right-Docked Stats

(defun nnus-group-format--collect-tags
    (row health srv-disambig sidebar-p has-topics ascii-p)
  "Collect prioritized inline micro-tags `(PRI TEXT FACE)' for ROW.
HEALTH, SRV-DISAMBIG, SIDEBAR-P, HAS-TOPICS, and ASCII-P filter and
format the tags."
  (let* ((lvl (aref row 1))
         (status (aref row 6))
         (sstate (nnus-group-format--row-server-state row))
         (op-fail (or (and health (plist-get health :oplog_failed)) 0))
         (op-pend (or (and health (plist-get health :oplog_pending)) 0))
         (feed-err (and health (plist-get health :feed_error)))
         (http-st (and health (plist-get health :feed_http_status)))
         (idle-p (and health (eq (plist-get health :imap_idle) t)))
         (tags nil))
    (cond
     ((not sidebar-p)
      (when srv-disambig
        (push (list 25 (concat "@" srv-disambig) 'nnus-group-server)
              tags))
      (cond
       ((>= lvl 9) (push (list 10 "[K]" 'nnus-group-killed) tags))
       ((= lvl 8) (push (list 10 "[Z]" 'nnus-group-zombie) tags))
       ((>= lvl 6)
        (push (list 10 "[U]" 'nnus-group-unsubscribed) tags)))
      (cond
       ((equal status "m")
        (push (list 18 "(mod)" 'nnus-ui-info) tags))
       ((equal status "n")
        (push (list 22 "(ro)" 'nnus-ui-muted) tags))
       ((member status '("x" "j"))
        (push (list 5 "(bogus)" 'nnus-group-error) tags))
       ((and (stringp status) (string-prefix-p "=" status))
        (push (list 24 (format "(%s)" status) 'nnus-ui-muted) tags)))
      (cond
       ((> op-fail 0)
        (push (list 2 (format (if ascii-p "[!%d fail]" "[⚠%d fail]")
                              op-fail)
                    'nnus-group-error)
              tags))
       ((and (stringp feed-err) (not (string-empty-p feed-err)))
        (let ((lbl (if (and (integerp http-st) (> http-st 0))
                       (format "[HTTP %d]" http-st)
                     (format "[%s]" feed-err))))
          (push (list 3 lbl 'nnus-group-error) tags))))
      (cond
       ((equal sstate "denied")
        (push (list 4 "[denied]" 'nnus-group-error) tags))
       ((equal sstate "auth_needed")
        (push (list 4 "[auth]" 'nnus-ui-warning) tags))
       ((equal sstate "offline")
        (push (list 6 "[offline]" 'nnus-ui-muted) tags))
       ((equal sstate "error")
        (push (list 4 "[srv-err]" 'nnus-group-error) tags)))
      (when (and (> op-pend 0) (= op-fail 0))
        (push (list 8 (format (if ascii-p "[~%d]" "[⟳%d]") op-pend)
                    'nnus-ui-warning)
              tags))
      (when idle-p
        (push (list 28 "IDLE" 'nnus-ui-positive) tags)))
     ((not has-topics)
      (when srv-disambig
        (push (list 25 (concat "@" srv-disambig) 'nnus-group-server)
              tags))
      (cond
       ((>= lvl 9) (push (list 10 "[K]" 'nnus-group-killed) tags))
       ((= lvl 8) (push (list 10 "[Z]" 'nnus-group-zombie) tags))
       ((>= lvl 6)
        (push (list 10 "[U]" 'nnus-group-unsubscribed) tags)))))
    (sort (nreverse tags) (lambda (a b) (< (car a) (car b))))))

(defun nnus-group-format--select-tags
    (tags tag-budget left-avail sidebar-p ascii-p &optional gstyle)
  "Pack TAGS within TAG-BUDGET and LEFT-AVAIL, returning `(KEPT . W)'.
SIDEBAR-P tightens per-tag width caps; ASCII-P selects `~' ellipsis.
GSTYLE accounts for wide GUI symbol glyphs."
  (let ((kept nil)
        (used 0))
    (dolist (tg tags)
      (let* ((cap (if sidebar-p
                      (max 4 (min 12 (1- tag-budget)))
                    (max 10 (min 22 (floor (* left-avail 0.42))))))
             (txt (nnus-group-format--fit-tag (nth 1 tg) cap ascii-p))
             (tw (nnus-render-visual-width txt gstyle))
             (need (+ 1 tw)))
        (when (and (> tw 0) (<= (+ used need) tag-budget))
          (push (cons txt (nth 2 tg)) kept)
          (setq used (+ used need)))))
    (cons (nreverse kept) used)))

(defun nnus-group-format--format-detail-right
    (row detail health now &optional ascii-p)
  "Build right-docked Two-Line metadata string for ROW.
DETAIL, HEALTH, and NOW supply watermarks, storage, and sync time.
ASCII-P selects ` | ' instead of ` · ' as the separator."
  (let ((parts nil)
        (sep (if ascii-p " | " " · "))
        (tot (or (aref row 4) 0))
        (dorm (or (and detail (plist-get detail :dormant)) 0))
        (ov-hi (and detail (plist-get detail :ov_high)))
        (act-cnt (and detail (plist-get detail :active_count)))
        (modseq (and detail (plist-get detail :highest_modseq)))
        (bstor (and detail (plist-get detail :body_storage)))
        (mbytes (and detail (plist-get detail :maildir_bytes)))
        (lsync (and health (plist-get health :last_sync))))
    (cond
     ((and (integerp modseq) (> modseq 0))
      (push (format "modseq %s" (nnus-render-compact-count modseq))
            parts))
     ((and (integerp ov-hi) (integerp act-cnt) (> act-cnt 0))
      (push (format "%s/%s"
                    (nnus-render-compact-count tot)
                    (nnus-render-compact-count act-cnt))
            parts))
     ((> tot 0)
      (push (format "%s total" (nnus-render-compact-count tot))
            parts)))
    (when (> dorm 0)
      (push (format "%s dorm" (nnus-render-compact-count dorm)) parts))
    (when (and (stringp bstor) (not (string-empty-p bstor)))
      (let ((sz (and (integerp mbytes) (> mbytes 0)
                     (nnus-render-format-bytes mbytes))))
        (push (if sz (format "%s %s" bstor sz) bstor) parts)))
    (when (and (integerp lsync) (> lsync 0))
      (push (nnus-render-format-date lsync 'relative nil now) parts))
    (mapconcat #'identity (nreverse parts) sep)))

(defun nnus-group-format--format-detail-left
    (row detail srv-disambig max-w ascii-p)
  "Build left-side Two-Line metadata string for ROW within MAX-W.
DETAIL supplies Agent category and params; SRV-DISAMBIG prevents
repeating an `@server' suffix already shown on line 1.  ASCII-P
selects the separator and ellipsis."
  (let* ((desc (nnus-render-sanitize-line (aref row 10)))
         (srv (nnus-group-format--row-server row))
         (cat (and detail (plist-get detail :agent_category)))
         (prm (and detail (plist-get detail :params_summary)))
         (sep (if ascii-p " | " " · "))
         (parts nil))
    (unless (string-empty-p desc)
      (push desc parts))
    (when (and (stringp srv) (not (string-empty-p srv))
               (not srv-disambig))
      (push (concat "@" srv) parts))
    (when (and (stringp cat) (not (string-empty-p cat))
               (not (equal cat "default")))
      (push (format "[%s]" cat) parts))
    (when (and (stringp prm) (not (string-empty-p prm)))
      (push prm parts))
    (let ((joined (mapconcat #'identity (nreverse parts) sep)))
      (if (string-empty-p joined)
          ""
        (nnus-render-fit-width joined (max 1 max-w) ascii-p)))))

;;;; Group and Topic Row Emitters

(defun nnus-group-format--emit-group-slots
    (b slots proto-col seg-gap tbl gstyle bg-face row-props)
  "Emit right-packed leading SLOTS before PROTO-COL into builder B.
SEG-GAP, TBL, GSTYLE, BG-FACE, and ROW-PROPS style each slot cell."
  (let ((m (length slots))
        (k 0))
    (dolist (sp slots)
      (let* ((key (car sp))
             (col (max 2 (- proto-col seg-gap (* 2 (- m k)))))
             (sf (nnus-render-compose-face
                  (nnus-render-glyph-face (cdr sp) key gstyle)
                  bg-face)))
        (nnus-render-emit-spacer
         b (nnus-render-align-spacer col)
         (append (list 'face (or bg-face 'default)) row-props))
        (nnus-render-emit
         b (nnus-render-glyph key tbl)
         (append (list 'face sf) row-props))
        (setq k (1+ k))))))

(defun nnus-group-format--emit-group-line1 (b row env)
  "Emit primary Group line for ROW into B using layout plist ENV.
Returns `(INTERACT-POS . LINE-SPAN)'."
  (let* ((l1-beg (cdr b))
         (tbl (plist-get env :tbl))
         (gstyle (plist-get env :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (bg-face (plist-get env :bg-face))
         (row-props (plist-get env :row-props))
         (proto-col (plist-get env :proto-col))
         (name-col (plist-get env :name-col))
         (deep-txt (plist-get env :deep-txt))
         (icon-sp (plist-get env :icon-sp))
         (icon-f (nnus-render-compose-face
                  (nnus-render-glyph-face (cdr icon-sp)
                                          (car icon-sp) gstyle)
                  bg-face))
         (right-w (plist-get env :right-w))
         (right-start (plist-get env :right-start))
         (desc-col (plist-get env :desc-col))
         (desc (plist-get env :desc))
         (show-tick (plist-get env :show-tick))
         (interact-pos 0))
    (nnus-group-format--emit-gutter
     b (plist-get env :active-p) tbl gstyle bg-face row-props)
    (nnus-group-format--emit-group-slots
     b (plist-get env :slots) proto-col (plist-get env :seg-gap)
     tbl gstyle bg-face row-props)
    (nnus-render-emit-spacer
     b (nnus-render-align-spacer proto-col)
     (append (list 'face (or bg-face 'default)) row-props))
    (unless (string-empty-p deep-txt)
      (nnus-render-emit
       b deep-txt
       (append (list 'face (nnus-render-compose-face
                            'nnus-ui-muted bg-face))
               row-props)))
    (nnus-render-emit
     b (nnus-render-glyph (car icon-sp) tbl)
     (append (list 'face icon-f) row-props))
    (nnus-render-emit-spacer
     b (nnus-render-align-spacer name-col)
     (append (list 'face (or bg-face 'default)) row-props))
    (setq interact-pos (cdr b))
    (nnus-render-emit
     b (plist-get env :name-fit)
     (append (list 'face (nnus-render-compose-face
                          (nnus-group-format--name-face row) bg-face)
                   'mouse-face 'highlight 'follow-link t)
             row-props))
    (dolist (tg (plist-get env :kept-tags))
      (nnus-render-emit
       b " " (append (list 'face (or bg-face 'default)) row-props))
      (nnus-render-emit
       b (car tg)
       (append (list 'face (nnus-render-compose-face
                            (cdr tg) bg-face))
               row-props)))
    (when (plist-get env :desc-on)
      (let ((dfit (nnus-render-fit-width
                   desc (max 8 (- right-start desc-col 2)) ascii-p)))
        (nnus-render-emit-spacer
         b (nnus-render-align-spacer desc-col)
         (append (list 'face (or bg-face 'default)) row-props))
        (nnus-render-emit
         b dfit
         (append (list 'face (nnus-render-compose-face
                              'nnus-group-description bg-face))
                 row-props))))
    (when show-tick
      (let ((tf (nnus-render-compose-face
                 (nnus-render-glyph-face 'nnus-group-ticked
                                         'ticked gstyle)
                 bg-face)))
        (nnus-render-emit-spacer
         b (nnus-render-align-right-spacer (+ 2 right-w))
         (append (list 'face (or bg-face 'default)) row-props))
        (nnus-render-emit
         b (nnus-render-glyph 'ticked tbl)
         (append (list 'face tf) row-props))
        (nnus-render-emit
         b (concat " " (plist-get env :tck-s))
         (append (list 'face (nnus-render-compose-face
                              'nnus-group-ticked bg-face))
                 row-props))))
    (nnus-render-emit-spacer
     b (nnus-render-align-right-spacer 7)
     (append (list 'face (or bg-face 'default)) row-props))
    (nnus-render-emit
     b (plist-get env :unr-str)
     (append (list 'face (plist-get env :unr-face)) row-props))
    (nnus-group-format--emit-line-end b bg-face row-props)
    (cons interact-pos (cons l1-beg (1- (cdr b))))))

(defun nnus-group-format--emit-group-line2 (b row env ctx)
  "Emit optional two-line detail row for ROW into B using ENV and CTX.
Returns `(BEG . END)' span for the emitted detail line."
  (let* ((l2-beg (cdr b))
         (lvl (aref row 1))
         (tbl (plist-get env :tbl))
         (gstyle (plist-get env :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (bg-face (plist-get env :bg-face))
         (row-props (plist-get env :row-props))
         (proto-col (plist-get env :proto-col))
         (name-col (plist-get env :name-col))
         (lvl-col (max 2 (- proto-col 3)))
         (dr-raw (nnus-group-format--format-detail-right
                  row (plist-get env :detail) (plist-get env :health)
                  (plist-get ctx :now) ascii-p))
         (dr-w (nnus-render-visual-width dr-raw gstyle))
         (show-dr (and (> dr-w 0)
                       (<= (+ name-col dr-w 6)
                           (plist-get env :right-end))))
         (dr (if show-dr dr-raw ""))
         (dr-w (if show-dr dr-w 0))
         (l2-avail (max 0 (- (plist-get env :right-end) name-col
                             (if (> dr-w 0) (+ dr-w 2) 0))))
         (dl (if (> l2-avail 0)
                 (nnus-group-format--format-detail-left
                  row (plist-get env :detail) (plist-get env :srv-disambig)
                  l2-avail ascii-p)
               ""))
         (mf (nnus-render-compose-face 'nnus-group-meta bg-face)))
    (nnus-group-format--emit-gutter
     b (plist-get env :active-p) tbl gstyle bg-face row-props)
    (nnus-render-emit-spacer
     b (nnus-render-align-spacer lvl-col)
     (append (list 'face (or bg-face 'default)) row-props))
    (nnus-render-emit
     b (format "L%d" lvl)
     (append (list 'face (nnus-render-compose-face
                          'nnus-group-level bg-face))
             row-props))
    (nnus-render-emit-spacer
     b (nnus-render-align-spacer name-col)
     (append (list 'face (or bg-face 'default)) row-props))
    (unless (string-empty-p dl)
      (nnus-render-emit b dl (append (list 'face mf) row-props)))
    (if (> dr-w 0)
        (progn
          (nnus-render-emit-spacer
           b (nnus-render-align-right-spacer (+ 2 dr-w))
           (append (list 'face (or bg-face 'default)) row-props))
          (nnus-render-emit b dr (append (list 'face mf) row-props)))
      (when bg-face
        (nnus-render-emit-spacer
         b (nnus-render-align-right-spacer 2)
         (append (list 'face bg-face) row-props))))
    (nnus-group-format--emit-line-end b bg-face row-props)
    (cons l2-beg (1- (cdr b)))))

(defun nnus-group-format--group-unread-face (row unr lvl bg-face)
  "Return composed unread count face for ROW with UNR, LVL, BG-FACE."
  (nnus-render-compose-face
   (cond
    ((null unr) 'nnus-ui-warning)
    ((and (> unr 0) (<= lvl 2) (nnus-group-format--mail-p row))
     'nnus-group-mail-1)
    ((> unr 0) 'nnus-group-count)
    (t 'nnus-group-count-zero))
   bg-face))

(defun nnus-group-format--group-env (entry ctx)
  "Build resolved geometry and data plist for Group ENTRY under CTX."
  (let* ((row (plist-get entry :row))
         (depth (or (plist-get entry :depth) 0))
         (owner (plist-get entry :owner))
         (gid (aref row 0))
         (lvl (aref row 1))
         (unr (aref row 2))
         (tck (or (aref row 3) 0))
         (name (nnus-render-sanitize-line (aref row 5)))
         (desc (nnus-render-sanitize-line (aref row 10)))
         (w (plist-get ctx :width))
         (sidebar-p (plist-get ctx :sidebar-p))
         (two-line-p (and (not sidebar-p)
                          (eq (plist-get ctx :layout) 'two-line)))
         (gstyle (plist-get ctx :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (pmarks (plist-get ctx :process-marks))
         (proc-p (and (hash-table-p pmarks) (gethash gid pmarks)))
         (active-p (eql gid (plist-get ctx :active-gid)))
         (su (and (hash-table-p (plist-get ctx :special-use))
                  (gethash gid (plist-get ctx :special-use))))
         (health (and (hash-table-p (plist-get ctx :health))
                      (gethash gid (plist-get ctx :health))))
         (detail (and (hash-table-p (plist-get ctx :detail))
                      (gethash gid (plist-get ctx :detail))))
         (srv (nnus-group-format--row-server row))
         (ncounts (plist-get ctx :name-counts))
         (srv-disambig
          (and (stringp srv) (not (string-empty-p srv))
               (hash-table-p ncounts)
               (> (gethash name ncounts 0) 1) srv))
         (bg-face (and (plist-get ctx :graphic-p)
                       active-p 'nnus-group-active))
         (max-ind (if sidebar-p 1 3))
         (comp-p (> depth max-ind))
         (deep-txt (if comp-p
                       (format (if ascii-p "..[%d] " "…[%d] ") depth)
                     ""))
         (proto-col (+ (if sidebar-p 4 7)
                       (if comp-p (* 2 max-ind) (* 2 depth))))
         (right-end (- w 2))
         (show-tick (and (> tck 0) (> w 38)))
         (tck-s (and show-tick (nnus-render-compact-count tck)))
         (tck-icon-w (if show-tick
                         (nnus-render-glyph-cells 'ticked gstyle)
                       0))
         (right-gap (if sidebar-p 1 2))
         (right-w (+ 5 (if show-tick
                           (+ tck-icon-w 1 (string-width tck-s) right-gap)
                         0)))
         (right-start (- right-end right-w))
         (desc-col (min 56 (max 42 (floor (* w 0.44)))))
         (desc-on (and (not sidebar-p) (not two-line-p)
                       (plist-get ctx :show-desc) (>= w 96)
                       (not (string-empty-p desc))
                       (>= (- right-start desc-col) 14)))
         (name-col (+ proto-col 3 (string-width deep-txt)))
         (left-lim (if desc-on
                       (- desc-col 2)
                     (- right-start (if sidebar-p 1 2))))
         (left-avail (max 1 (- left-lim name-col)))
         (tags (nnus-group-format--collect-tags
                row health srv-disambig sidebar-p
                (plist-get ctx :has-topics) ascii-p))
         (min-name (min (if sidebar-p 10 18)
                        (max 4 (string-width name))))
         (tag-pack (nnus-group-format--select-tags
                    tags (max 0 (- left-avail min-name))
                    left-avail sidebar-p ascii-p gstyle)))
    (list :gid gid :owner owner :desc desc :two-line-p two-line-p
          :gstyle gstyle :tbl (nnus-render-glyph-table gstyle)
          :active-p active-p :health health :detail detail
          :srv-disambig srv-disambig :bg-face bg-face
          :row-props (append (list 'nnus-gid gid
                                   'read-only t 'front-sticky t)
                             (when owner
                               (list 'nnus-topic-owner owner)))
          :deep-txt deep-txt :seg-gap (if sidebar-p 0 1)
          :proto-col proto-col :name-col name-col
          :slots (nnus-group-format--leading-slots
                  row proc-p health (if sidebar-p 1 2))
          :icon-sp (nnus-group-format--icon-spec row su)
          :right-end right-end :right-w right-w
          :right-start right-start :right-gap right-gap
          :desc-col desc-col :desc-on desc-on
          :show-tick show-tick :tck-s tck-s
          :unr-str (nnus-group-format--pad-right
                    (if (null unr) "*"
                      (nnus-render-compact-count unr))
                    5)
          :unr-face (nnus-group-format--group-unread-face
                     row unr lvl bg-face)
          :kept-tags (car tag-pack)
          :name-fit (nnus-group-format--fit-name
                     name (max 1 (- left-avail (cdr tag-pack)))
                     ascii-p))))

(defun nnus-group-format--emit-group (b entry ctx)
  "Emit a single-line or two-line Group ENTRY into builder B.
CTX supplies viewport width, style, active state, and lookup maps.
Returns a span vector `[group GID OWNER BEG END INTERACT LINES]'."
  (let* ((row (plist-get entry :row))
         (env (nnus-group-format--group-env entry ctx))
         (beg (cdr b))
         (l1 (nnus-group-format--emit-group-line1 b row env))
         (lines (list (cdr l1))))
    (when (plist-get env :two-line-p)
      (push (nnus-group-format--emit-group-line2 b row env ctx) lines))
    (vector 'group (plist-get env :gid) (plist-get env :owner)
            beg (cdr b) (car l1) (nreverse lines))))

(defun nnus-group-format--topic-rollups
    (st hidden w sidebar-p tbl gstyle ascii-p)
  "Build right-side rollup chips `(PARTS . WIDTH)' for Topic stats ST.
HIDDEN, W, SIDEBAR-P, TBL, GSTYLE, and ASCII-P filter and format
error, process mark, ticked, and group-count chips."
  (let ((gcnt (nth 0 st))
        (tcnt (nth 2 st))
        (mcnt (nth 3 st))
        (ecnt (nth 4 st))
        (r-parts nil)
        (r-w 5))
    (when (and (> ecnt 0) (or (not sidebar-p) (> w 26)))
      (let* ((eg (if ascii-p "!" (nnus-render-glyph 'group-error tbl)))
             (ef (if ascii-p
                     'nnus-group-error
                   (nnus-render-glyph-face
                    'nnus-group-error 'group-error gstyle)))
             (ns (number-to-string ecnt))
             (ew (+ (if ascii-p 1 (nnus-render-glyph-cells
                                   'group-error gstyle))
                    (string-width ns))))
        (push (list (cons eg ef) (cons ns 'nnus-group-error)) r-parts)
        (setq r-w (+ r-w ew 2))))
    (when (and (> mcnt 0) (not sidebar-p))
      (let ((txt (format "#%d" mcnt)))
        (push (list (cons txt 'nnus-group-process)) r-parts)
        (setq r-w (+ r-w (string-width txt) 2))))
    (when (and (> tcnt 0) (> w 38))
      (let* ((tg (nnus-render-glyph 'ticked tbl))
             (ts (nnus-render-compact-count tcnt))
             (tf (nnus-render-glyph-face
                  'nnus-group-ticked 'ticked gstyle))
             (tw (+ (nnus-render-glyph-cells 'ticked gstyle)
                    1 (string-width ts))))
        (push (list (cons tg tf)
                    (cons (concat " " ts) 'nnus-group-ticked))
              r-parts)
        (setq r-w (+ r-w tw 2))))
    (when (and (not sidebar-p) (not hidden) (> gcnt 0))
      (let ((txt (format "%dg" gcnt)))
        (push (list (cons txt 'nnus-topic-count)) r-parts)
        (setq r-w (+ r-w (string-width txt) 2))))
    (cons (nreverse r-parts) r-w)))

(defun nnus-group-format--topic-env (entry ctx)
  "Precompute layout fields for Topic header ENTRY using CTX."
  (let* ((trow (plist-get entry :row))
         (depth (or (plist-get entry :depth) 0))
         (st (or (plist-get entry :stats) '(0 0 0 0 0)))
         (tid (aref trow 0))
         (name (nnus-render-sanitize-line (aref trow 2)))
         (hidden (let ((v (aref trow 4))) (and v (not (eq v :false)))))
         (gcnt (nth 0 st))
         (ucnt (nth 1 st))
         (w (plist-get ctx :width))
         (sidebar-p (plist-get ctx :sidebar-p))
         (gstyle (plist-get ctx :gstyle))
         (ascii-p (eq gstyle 'ascii))
         (tbl (nnus-render-glyph-table gstyle))
         (bg-face (and (plist-get ctx :graphic-p)
                       (= depth 0) 'nnus-topic-heading))
         (max-ind (if sidebar-p 1 3))
         (comp-p (> depth max-ind))
         (ind-w (if comp-p (* 2 max-ind) (* 2 depth)))
         (deep-txt (if comp-p
                       (format (if ascii-p "..[%d] " "…[%d] ") depth)
                     ""))
         (chev-key (if hidden 'topic-closed 'topic-open))
         (sfx (cond ((and hidden (> gcnt 0)) (format " (+%d)" gcnt))
                    (hidden " (collapsed)")
                    ((= gcnt 0) " (empty)")
                    (t "")))
         (rollups (nnus-group-format--topic-rollups
                   st hidden w sidebar-p tbl gstyle ascii-p))
         (r-w (cdr rollups))
         (start-col (+ 2 ind-w))
         (chev-end (+ start-col (string-width deep-txt) 3))
         (avail (max 1 (- w 2 r-w chev-end 2)))
         (show-sfx (and (> (string-width sfx) 0)
                        (>= (- avail (string-width sfx)) 4))))
    (list :tid tid :depth depth :gstyle gstyle :tbl tbl
          :bg-face bg-face
          :row-props (list 'nnus-tid tid 'nnus-topic-depth depth
                           'read-only t 'front-sticky t)
          :ind-w ind-w :start-col start-col :deep-txt deep-txt
          :chev-key chev-key :chev-end chev-end
          :chev-f (nnus-render-compose-face
                   (nnus-render-glyph-face 'nnus-ui-muted
                                           chev-key gstyle)
                   bg-face)
          :title-f (nnus-render-compose-face
                    (cond ((= gcnt 0) 'nnus-topic-empty)
                          ((= depth 0) 'nnus-topic)
                          (t 'nnus-topic-sub))
                    bg-face)
          :sfx sfx :show-sfx show-sfx
          :name-fit (nnus-render-fit-width
                     name (if show-sfx
                              (- avail (string-width sfx))
                            avail)
                     ascii-p)
          :r-parts (car rollups) :r-w r-w
          :unr-str (nnus-group-format--pad-right
                    (nnus-render-compact-count ucnt) 5)
          :unr-f (nnus-render-compose-face
                  (if (> ucnt 0) 'nnus-header-line-unread
                    'nnus-group-count-zero)
                  bg-face))))

(defun nnus-group-format--emit-topic (b entry ctx)
  "Emit a Topic header row ENTRY into builder B using CTX.
Returns a span vector `[topic TID DEPTH BEG END INTERACT LINES]'."
  (let* ((env (nnus-group-format--topic-env entry ctx))
         (bg-face (plist-get env :bg-face))
         (row-props (plist-get env :row-props))
         (beg (cdr b))
         (interact-pos 0))
    (nnus-group-format--emit-gutter
     b nil (plist-get env :tbl) (plist-get env :gstyle)
     bg-face row-props)
    (when (> (plist-get env :ind-w) 0)
      (nnus-render-emit-spacer
       b (nnus-render-align-spacer (plist-get env :start-col))
       (append (list 'face (or bg-face 'default)) row-props)))
    (unless (string-empty-p (plist-get env :deep-txt))
      (nnus-render-emit
       b (plist-get env :deep-txt)
       (append (list 'face (nnus-render-compose-face
                            'nnus-ui-muted bg-face))
               row-props)))
    (nnus-render-emit
     b (nnus-render-glyph (plist-get env :chev-key)
                          (plist-get env :tbl))
     (append (list 'face (plist-get env :chev-f)) row-props))
    (nnus-render-emit-spacer
     b (nnus-render-align-spacer (plist-get env :chev-end))
     (append (list 'face (or bg-face 'default)) row-props))
    (setq interact-pos (cdr b))
    (nnus-render-emit
     b (plist-get env :name-fit)
     (append (list 'face (plist-get env :title-f)
                   'mouse-face 'highlight 'follow-link t)
             row-props))
    (when (plist-get env :show-sfx)
      (nnus-render-emit
       b (plist-get env :sfx)
       (append (list 'face (nnus-render-compose-face
                            'nnus-topic-count bg-face))
               row-props)))
    (when (plist-get env :r-parts)
      (nnus-render-emit-spacer
       b (nnus-render-align-right-spacer (+ 2 (plist-get env :r-w)))
       (append (list 'face (or bg-face 'default)) row-props))
      (dolist (rp (plist-get env :r-parts))
        (dolist (seg rp)
          (nnus-render-emit
           b (car seg)
           (append (list 'face (nnus-render-compose-face
                                (cdr seg) bg-face))
                   row-props)))
        (nnus-render-emit
         b "  " (append (list 'face (or bg-face 'default)) row-props))))
    (nnus-render-emit-spacer
     b (nnus-render-align-right-spacer 7)
     (append (list 'face (or bg-face 'default)) row-props))
    (nnus-render-emit
     b (plist-get env :unr-str)
     (append (list 'face (plist-get env :unr-f)) row-props))
    (nnus-group-format--emit-line-end b bg-face row-props)
    (vector 'topic (plist-get env :tid) (plist-get env :depth)
            beg (cdr b) interact-pos
            (list (cons beg (1- (cdr b)))))))

(defun nnus-group-format--emit-ungrouped (b ctx)
  "Emit the ungrouped section heading into builder B for CTX."
  (let* ((beg (cdr b))
         (row-props '(read-only t front-sticky t))
         (gstyle (plist-get ctx :gstyle))
         (tbl (nnus-render-glyph-table gstyle)))
    (nnus-group-format--emit-gutter b nil tbl gstyle nil row-props)
    (nnus-render-emit
     b "(Ungrouped)" (append '(face nnus-topic-empty) row-props))
    (nnus-render-emit-spacer
     b (nnus-render-align-right-spacer 2)
     (append '(face default) row-props))
    (nnus-group-format--emit-line-end b nil row-props)
    (vector 'ungrouped nil 0 beg (cdr b) (+ beg 2) nil)))

;;;; Banners, Empty Notice, and Public Entry Points

(defun nnus-group-format--name-counts (rows)
  "Return hash table counting occurrences of each group name in ROWS."
  (let ((tbl (make-hash-table :test 'equal :size (max 16 (length rows)))))
    (dolist (row rows tbl)
      (let ((nm (nnus-render-sanitize-line (aref row 5))))
        (puthash nm (1+ (gethash nm tbl 0)) tbl)))))

(defun nnus-group-format-flat-entries (rows)
  "Convert flat group ROWS list into normalized display entry plists."
  (mapcar (lambda (row)
            (list :kind 'group :row row :depth 0 :owner nil))
          rows))

(defun nnus-group-format-viewport (ctx)
  "Format `*nnus-group*' viewport described by CTX.
Returns plist `(:text :spans :banner-lines)' where `:text' is a fully
propertized string ready for direct buffer insertion and `:spans' is
a list of row span descriptors relative to offset 0."
  (let* ((w (max 12 (or (plist-get ctx :width) 80)))
         (thresh (or (plist-get ctx :sidebar-threshold) 48))
         (sidebar-p (<= w thresh))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (graphic-p (plist-get ctx :graphic-p))
         (ep (if graphic-p (or (plist-get ctx :entry-padding) 0.2) 0))
         (tp (if graphic-p (or (plist-get ctx :topic-padding) 0.35) 0))
         (entries (plist-get ctx :entries))
         (has-topics (cl-some (lambda (e)
                                (eq (plist-get e :kind) 'topic))
                              entries))
         (full-ctx (append (list :width w
                                 :sidebar-p sidebar-p
                                 :gstyle gstyle
                                 :has-topics has-topics
                                 :name-counts
                                 (nnus-group-format--name-counts
                                  (plist-get ctx :rows))
                                 :now (or (plist-get ctx :now)
                                          (floor (float-time))))
                           ctx))
         (b (nnus-render-make-builder))
         (blines (nnus-render-emit-banners
                  #'nnus-render-emit b (plist-get ctx :banners) w))
         (spans nil)
         (prev-kind nil))
    (if (null entries)
        (nnus-render-emit-empty-notice
         #'nnus-render-emit #'nnus-render-emit-spacer b
         (or (plist-get ctx :empty-notice)
             '("No groups shown." . "[L] list all · [g] sync"))
         w "No groups shown." 'nnus-group-empty 'nnus-ui-muted)
      (dolist (entry entries)
        (let ((kind (plist-get entry :kind))
              (depth (or (plist-get entry :depth) 0)))
          (when prev-kind
            (cond
             ((and (eq kind 'topic) (= depth 0) (> tp 0))
              (nnus-render-emit-pad-line #'nnus-render-emit b tp))
             ((and (eq kind 'ungrouped) (> tp 0))
              (nnus-render-emit-pad-line #'nnus-render-emit b tp))
             ((and (eq kind 'group) (eq prev-kind 'group) (> ep 0))
              (nnus-render-emit-pad-line #'nnus-render-emit b ep))))
          (pcase kind
            ('group
             (push (nnus-group-format--emit-group b entry full-ctx)
                   spans))
            ('topic
             (push (nnus-group-format--emit-topic b entry full-ctx)
                   spans))
            ('ungrouped
             (push (nnus-group-format--emit-ungrouped b full-ctx)
                   spans)))
          (setq prev-kind kind))))
    (list :text (nnus-render-build b)
          :spans (nreverse spans)
          :banner-lines blines)))

(defun nnus-group-format-header-spec (ctx)
  "Build structured two-zone header-line plist from Group CTX."
  (let* ((connected (not (eq (plist-get ctx :connected) nil)))
         (plugged (plist-get ctx :plugged))
         (status (plist-get ctx :status))
         (syncing (and (stringp status) (not (string-empty-p status))))
         (last-sync (plist-get ctx :last-sync))
         (now (or (plist-get ctx :now) (floor (float-time))))
         (topic-p (plist-get ctx :topic-mode))
         (hide-empty (and topic-p (not (plist-get ctx :show-empty))))
         (filter-lbl (or (plist-get ctx :filter-label) "subscribed"))
         (layout (or (plist-get ctx :layout) 'single-line))
         (unread (or (plist-get ctx :unread) 0))
         (shown (or (plist-get ctx :shown) 0))
         (ticked (or (plist-get ctx :ticked) 0))
         (marked (or (plist-get ctx :marked) 0))
         (errors (or (plist-get ctx :errors) 0))
         (wb-fail (or (plist-get ctx :writeback-failed) 0))
         (wb-pend (or (plist-get ctx :writeback-pending) 0))
         (cfg-warn (or (plist-get ctx :config-warnings) 0))
         (sym-arg (plist-get ctx :symbolic-arg))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (ascii-p (eq gstyle 'ascii))
         (act-val (cond
                   ((not connected) "Disconnected")
                   ((not plugged) "Offline")
                   (syncing (if ascii-p "Syncing..." "Syncing…"))
                   ((and (integerp last-sync) (> last-sync 0))
                    (nnus-render-format-date last-sync 'relative
                                             nil now))
                   (t "Ready")))
         (act-face (cond
                    ((not connected) 'nnus-group-error)
                    ((not plugged) 'nnus-ui-warning)
                    (syncing 'nnus-ui-info)
                    (t 'nnus-header-line-action-value)))
         (sb-label (cond
                    ((not connected) "Disconn.")
                    ((not plugged) "Offline")
                    (syncing (if ascii-p "Sync..." "Sync…"))
                    (topic-p "Topics")
                    (t "Groups")))
         (sb-face (cond
                   ((not connected) 'nnus-group-error)
                   ((not plugged) 'nnus-ui-warning)
                   (syncing 'nnus-ui-info)
                   (t 'nnus-header-line-info-label)))
         (extras nil))
    (when (> wb-fail 0)
      (push (list 2 (format "writeback: %d failed!" wb-fail)
                  'nnus-group-error)
            extras))
    (when (> errors 0)
      (push (list 2 (format "%d error%s"
                            errors (if (= errors 1) "" "s"))
                  'nnus-group-error)
            extras))
    (when (> cfg-warn 0)
      (push (list 4 (format "%d config warn" cfg-warn)
                  'nnus-ui-warning)
            extras))
    (when (> wb-pend 0)
      (push (list 5 (format "writeback: %d pending" wb-pend)
                  'nnus-ui-warning)
            extras))
    (when (> marked 0)
      (push (list 6 (format "#%d" marked) 'nnus-group-process) extras))
    (when (> ticked 0)
      (push (list 8 (format (if ascii-p "!%s" "★%s")
                            (nnus-render-compact-count ticked))
                  'nnus-group-ticked)
            extras))
    (when (eq layout 'two-line)
      (push (list 10 "two-line" 'nnus-ui-muted) extras))
    (when hide-empty
      (push (list 10 "hide-empty" 'nnus-ui-muted) extras))
    (when (characterp sym-arg)
      (push (list 10 (format "[sym:%c]" sym-arg) 'nnus-ui-info) extras))
    (list :action-label (if (or (not connected) (not plugged) syncing)
                            ""
                          "Update:")
          :action-value act-val
          :action-face act-face
          :info-label (if topic-p "Topics:" "Groups:")
          :info-value filter-lbl
          :extras (nreverse extras)
          :unread unread
          :shown shown
          :total-icon 'groups-total
          :sidebar-threshold (or (plist-get ctx :sidebar-threshold) 48)
          :sidebar-label sb-label
          :sidebar-face sb-face)))

(provide 'nnus-group-format)
;;; nnus-group-format.el ends here
