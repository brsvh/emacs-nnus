;;; nnus-article-format.el --- Pure Article layout engine for nnus -*- lexical-binding: t; -*-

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

;; Pure functional formatting and geometry engine for `*nnus-article*'.
;;
;; Implements the shared horizontal safe-gap and band frame, header
;; cards with adaptive label alignment and boring-header suppression,
;; suspicious-header warnings, multi-line soft-wrapped attachment
;; pills, prose reading measure capping on graphic frames, citation
;; attribution detection, tiered GUI quote bars versus TTY `>' quotes,
;; enhanced folded-quote summaries, full-band unified diff and subtle
;; code-block styling, soft-wrapped status and cryptographic dual
;; boundary banners, MIME buttons with undownloaded placeholders, and
;; adaptive two-zone Article header-line specifications.
;;
;; Mutates zero buffer state, accesses zero private symbols across
;; modules, and never calls `string-pixel-width' on the render path.

;;; Code:

(require 'cl-lib)
(require 'diff-mode)
(require 'nnus-faces)
(require 'nnus-render)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

;;;; Shared String Builder and Band Primitives

(defun nnus-article-format--make-builder ()
  "Return mutable `(CHUNKS . OFFSET)' chunk-string builder."
  (cons nil 0))

(defun nnus-article-format--emit (b str &optional props)
  "Append STR with optional text PROPS to builder B."
  (when (> (length str) 0)
    (let ((chunk (if props
                     (apply #'propertize str props)
                   str)))
      (push chunk (car b))
      (setcdr b (+ (cdr b) (length str))))))

(defun nnus-article-format--emit-spacer (b spacer-str props)
  "Append aligned SPACER-STR to builder B with `:display' and PROPS."
  (let ((disp (get-text-property 0 'display spacer-str)))
    (nnus-article-format--emit
     b " " (append (list 'display disp) props))))

(defun nnus-article-format--compose-face (fg bg)
  "Combine foreground face FG with optional surface face BG."
  (cond
   ((null bg) (or fg 'default))
   ((null fg) bg)
   ((listp fg) (append fg (list bg)))
   (t (list fg bg))))

(defun nnus-article-format--build (b)
  "Finalize builder B into a single concatenated string."
  (if (car b) (apply #'concat (nreverse (car b))) ""))

(defun nnus-article-format-size (bytes)
  "Format integer BYTES as a concise human-readable byte string."
  (let ((n (max 0 (or bytes 0))))
    (cond
     ((>= n (* 1024 1024))
      (format "%.1f MiB" (/ (float n) 1048576.0)))
     ((>= n 1024)
      (format "%.1f KiB" (/ (float n) 1024.0)))
     (t (format "%d B" n)))))

(defun nnus-article-format-pad-line (height graphic-p)
  "Return a GUI vertical separator line of HEIGHT, or empty on TTY.
When GRAPHIC-P is nil or HEIGHT is non-positive, returns empty string
so terminals preserve a strict integer line grid."
  (if (and graphic-p (numberp height) (> height 0))
      (propertize "\n"
                  'face (list :height height)
                  'read-only t
                  'front-sticky t)
    ""))

(defun nnus-article-format-rule (width gstyle)
  "Return a full-width inner horizontal rule line for WIDTH and GSTYLE."
  (let* ((inner (max 16 (- (max 24 (or width 72)) 4)))
         (ch (if (eq gstyle 'ascii) ?- ?─))
         (rule (make-string inner ch)))
    (concat
     (propertize "  " 'face 'default 'read-only t 'front-sticky t)
     (propertize rule
                 'face 'nnus-surface-separator
                 'read-only t 'front-sticky t)
     (propertize "\n" 'read-only t 'front-sticky t))))

;;;; Header Extraction, Filtering, and Security Checks

(defun nnus-article-format-extract-email (text)
  "Extract the primary lowercase email address from RFC 5322 TEXT.
Returns nil when TEXT does not contain an email address."
  (when (and (stringp text) (not (string-empty-p text)))
    (let ((clean (string-trim text)))
      (cond
       ((string-match "<\\([^<> \t\r\n]+@[^<> \t\r\n]+\\)>" clean)
        (downcase (match-string 1 clean)))
       ((string-match
         "\\([[:alnum:]._%+-]+@[[:alnum:].-]+\\.[[:alpha:]]\\{2,\\}\\)"
         clean)
        (downcase (match-string 1 clean)))
       (t nil)))))

(defun nnus-article-format--header-lookup (headers target)
  "Return the first value for header TARGET in HEADERS, or nil."
  (let ((want (downcase target))
        (found nil))
    (dolist (pair headers found)
      (unless found
        (let ((name (if (vectorp pair) (aref pair 0) (car pair)))
              (val (if (vectorp pair) (aref pair 1) (cdr pair))))
          (when (and (stringp name) (equal (downcase name) want))
            (setq found val)))))))

(defun nnus-article-format--normalize-groups (val)
  "Return normalized lowercase comma-separated group string for VAL."
  (if (stringp val)
      (mapconcat #'string-trim
                 (split-string (downcase val) "," t)
                 ",")
    ""))

(defun nnus-article-format--has-bidi-p (str)
  "Return non-nil when STR contains Unicode bidirectional overrides."
  (and (stringp str)
       (string-match-p
        "[\u202A-\u202E\u2066-\u2069]" str)))

(defun nnus-article-format-suspicious-headers (headers)
  "Inspect RFC 5322 HEADERS for spoofed display names, Bidi, or IDN.
Returns a list of concise warning messages, or nil when clean."
  (let ((warns nil)
        (from (nnus-article-format--header-lookup headers "from"))
        (reply-to (nnus-article-format--header-lookup headers "reply-to"))
        (subject (nnus-article-format--header-lookup headers "subject")))
    (when (and (stringp from)
               (string-match
                "\\`\\(.*?\\)<\\([^<> \t\r\n]+@[^<> \t\r\n]+\\)>"
                from))
      (let* ((disp (match-string 1 from))
             (real (downcase (match-string 2 from)))
             (fake (nnus-article-format-extract-email disp)))
        (when (and fake (not (equal fake real)))
          (push (format "From display name embeds %s (actual: %s)"
                        fake real)
                warns))))
    (when (or (nnus-article-format--has-bidi-p from)
              (nnus-article-format--has-bidi-p subject))
      (push "Header contains Unicode bidirectional override characters"
            warns))
    (dolist (pair (list (cons "From" from)
                        (cons "Reply-To" reply-to)))
      (let ((val (cdr pair)))
        (when (and (stringp val)
                   (let ((case-fold-search t))
                     (string-match-p "@[^ \t<>]*xn--" val)))
          (push (format "%s uses Punycode IDN domain" (car pair))
                warns))))
    (nreverse warns)))

(defun nnus-article-format-filter-headers
    (headers visible-headers boring-headers all-p)
  "Filter and order HEADERS using VISIBLE-HEADERS and BORING-HEADERS.
When ALL-P is non-nil or VISIBLE-HEADERS is nil, returns HEADERS
unfiltered so full-header inspection preserves every field."
  (if (or all-p (null visible-headers))
      headers
    (let* ((by-key (make-hash-table :test 'equal))
           (from-addr (nnus-article-format-extract-email
                       (nnus-article-format--header-lookup
                        headers "from")))
           (ng-norm (nnus-article-format--normalize-groups
                     (nnus-article-format--header-lookup
                      headers "newsgroups")))
           (ordered nil))
      (dolist (pair headers)
        (let* ((name (if (vectorp pair) (aref pair 0) (car pair)))
               (k (downcase (or name ""))))
          (puthash k (append (gethash k by-key) (list pair)) by-key)))
      (dolist (want visible-headers)
        (let ((key (downcase want)))
          (dolist (pair (gethash key by-key))
            (let* ((val (if (vectorp pair) (aref pair 1) (cdr pair)))
                   (trimmed (if (stringp val) (string-trim val) ""))
                   (skip
                    (or (and (memq 'empty boring-headers)
                             (string-empty-p trimmed))
                        (and (equal key "reply-to")
                             (memq 'reply-to boring-headers)
                             from-addr
                             (equal (nnus-article-format-extract-email
                                     trimmed)
                                    from-addr))
                        (and (equal key "followup-to")
                             (memq 'followup-to boring-headers)
                             (not (string-empty-p ng-norm))
                             (equal
                              (nnus-article-format--normalize-groups
                               trimmed)
                              ng-norm)))))
              (unless skip
                (push pair ordered))))))
      (if ordered (nreverse ordered) headers))))

(defun nnus-article-format-header-face (name val)
  "Return semantic value face for header NAME with string value VAL."
  (pcase (downcase (or name ""))
    ("subject" 'nnus-article-header-subject)
    ("from" 'nnus-article-header-from)
    ("newsgroups"
     (if (and (stringp val) (string-search "," val))
         'nnus-article-header-crosspost
       'nnus-article-header-value))
    ((or "reply-to" "followup-to" "mail-followup-to"
         "mail-copies-to" "resent-from")
     'nnus-article-header-routing)
    ((or "date" "x-sent") 'nnus-article-header-date)
    (_ 'nnus-article-header-value)))

(defun nnus-article-format-context-line (ctx)
  "Build optional one-line thread and source context string from CTX.
CTX is a plist with `:thread', `:xref', `:server-kind', `:group-name',
`:enclosures', `:revisions', `:fetched-remote', and `:gstyle'."
  (let* ((thread (plist-get ctx :thread))
         (depth (and (listp thread) (plist-get thread :depth)))
         (parent (and (listp thread) (plist-get thread :parent)))
         (xref (plist-get ctx :xref))
         (skind (plist-get ctx :server-kind))
         (gname (plist-get ctx :group-name))
         (enc (or (plist-get ctx :enclosures) 0))
         (revs (plist-get ctx :revisions))
         (ascii-p (eq (plist-get ctx :gstyle) 'ascii))
         (sep (if ascii-p " | " " · "))
         (parts nil))
    (when (and (integerp depth) (> depth 0))
      (push (format "Thread depth %d" depth) parts))
    (when (and parent (or (null depth) (= depth 0)))
      (push "Followup" parts))
    (when (and (sequencep xref) (> (length xref) 1))
      (push (format "Crossposted (%d groups)" (length xref)) parts))
    (pcase skind
      ("feed"
       (push (if (and (stringp gname) (not (string-empty-p gname)))
                 (format "Feed: %s" gname)
               "Feed")
             parts)
       (when (> enc 0)
         (push (format "%d enclosure%s" enc (if (= enc 1) "" "s"))
               parts))
       (when (and (integerp revs) (> revs 1))
         (push (format "%d revisions" revs) parts)))
      ("maildir" (push "Maildir (local)" parts))
      ("imap" (push "IMAP" parts))
      ("search"
       (when (and (stringp gname) (not (string-empty-p gname)))
         (push (format "Origin: %s" gname) parts))))
    (when parts
      (mapconcat #'identity (nreverse parts) sep))))

(defun nnus-article-format-headers (ctx)
  "Render RFC 5322 header card from CTX into a propertized string.
CTX accepts `:headers', `:width', `:style', `:all-p', `:highlight-p',
`:date-user-p', `:date-epoch', `:date-user-format',
`:visible-headers', `:boring-headers', `:context-line', `:gstyle',
and `:graphic-p'.  Returns plist `(:text STR :header-end POS)'."
  (let* ((raw-hdrs (plist-get ctx :headers))
         (all-p (plist-get ctx :all-p))
         (headers (nnus-article-format-filter-headers
                   raw-hdrs
                   (plist-get ctx :visible-headers)
                   (plist-get ctx :boring-headers)
                   all-p))
         (w (max 24 (or (plist-get ctx :width) 72)))
         (inner (max 16 (- w 4)))
         (style (or (plist-get ctx :style) 'card))
         (hl-p (plist-get ctx :highlight-p))
         (graphic-p (plist-get ctx :graphic-p))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (card-bg (and graphic-p hl-p (eq style 'card)
                       'nnus-article-header-card))
         (align-p (and (not all-p)
                       (not (eq style 'classic))
                       (>= inner 54)))
         (label-cap (if (>= inner 64) 18 14))
         (max-lbl 0)
         (date-user-p (plist-get ctx :date-user-p))
         (date-epoch (plist-get ctx :date-epoch))
         (date-fmt (or (plist-get ctx :date-user-format)
                       "%a, %b %d %Y %T %Z"))
         (ctx-line (plist-get ctx :context-line))
         (b (nnus-article-format--make-builder))
         (base-props '(read-only t front-sticky t)))
    (when align-p
      (dolist (pair headers)
        (let ((name (if (vectorp pair) (aref pair 0) (car pair))))
          (when (stringp name)
            (setq max-lbl (max max-lbl (+ (string-width name) 2))))))
      (setq max-lbl (min label-cap (max 6 max-lbl))))
    (dolist (pair headers)
      (let* ((name (if (vectorp pair) (aref pair 0) (car pair)))
             (raw-val (if (vectorp pair) (aref pair 1) (cdr pair)))
             (val (if (and date-user-p
                           (integerp date-epoch)
                           (equal (downcase (or name "")) "date"))
                      (format-time-string
                       date-fmt (seconds-to-time date-epoch))
                    (or raw-val "")))
             (prefix (concat name ":"))
             (pad-sp (if align-p
                         (max 1 (- max-lbl (string-width prefix)))
                       1))
             (lbl-str (concat prefix (make-string pad-sp ?\s)))
             (lbl-w (string-width lbl-str))
             (val-w (max 12 (- inner lbl-w)))
             (cont-indent (if align-p
                              (make-string lbl-w ?\s)
                            "  "))
             (wrapped (nnus-render-wrap-text val val-w))
             (lines (split-string wrapped "\n"))
             (nface (if hl-p
                        (nnus-article-format--compose-face
                         'nnus-article-header-name card-bg)
                      'default))
             (vface (if hl-p
                        (nnus-article-format--compose-face
                         (nnus-article-format-header-face name val)
                         card-bg)
                      'default))
             (pad-face (or card-bg 'default))
             (first t))
        (dolist (ln lines)
          (nnus-article-format--emit
           b " " (append '(face default) base-props))
          (nnus-article-format--emit
           b " " (append (list 'face pad-face) base-props))
          (if first
              (nnus-article-format--emit
               b lbl-str (append (list 'face nface) base-props))
            (nnus-article-format--emit
             b cont-indent (append (list 'face pad-face) base-props)))
          (nnus-article-format--emit
           b ln (append (list 'face vface) base-props))
          (when card-bg
            (nnus-article-format--emit-spacer
             b (nnus-render-align-right-spacer 1)
             (append (list 'face card-bg) base-props))
            (nnus-article-format--emit
             b " " (append '(face default) base-props)))
          (nnus-article-format--emit b "\n" base-props)
          (setq first nil))))
    (when (and (stringp ctx-line) (not (string-empty-p ctx-line)))
      (let* ((wrapped (split-string (nnus-render-wrap-text ctx-line inner) "\n"))
             (cface (nnus-article-format--compose-face
                     'nnus-ui-muted card-bg))
             (pad-face (or card-bg 'default)))
        (dolist (ln wrapped)
          (nnus-article-format--emit
           b " " (append '(face default) base-props))
          (nnus-article-format--emit
           b " " (append (list 'face pad-face) base-props))
          (nnus-article-format--emit
           b ln (append (list 'face cface) base-props))
          (when card-bg
            (nnus-article-format--emit-spacer
             b (nnus-render-align-right-spacer 1)
             (append (list 'face card-bg) base-props))
            (nnus-article-format--emit
             b " " (append '(face default) base-props)))
          (nnus-article-format--emit b "\n" base-props))))
    (let ((hdr-end (cdr b)))
      (when (> hdr-end 0)
        (if (memq style '(card compact))
            (progn
              (when (and graphic-p (eq style 'card))
                (nnus-article-format--emit
                 b (nnus-article-format-pad-line 0.15 graphic-p)))
              (nnus-article-format--emit
               b (nnus-article-format-rule w gstyle)))
          (nnus-article-format--emit b "\n" base-props)))
      (list :text (nnus-article-format--build b)
            :header-end hdr-end))))

;;;; Soft-Wrapped Banners, Cryptographic Boundaries, and Pills

(defun nnus-article-format-banner
    (kind text width gstyle graphic-p &optional actions)
  "Render a soft-wrapped banner of KIND with TEXT inside WIDTH columns.
GSTYLE and GRAPHIC-P choose glyphs and GUI versus TTY surface fills.
Optional ACTIONS is a list of `(LABEL PROP VAL)' clickable buttons
appended cleanly without truncation.  Returns `(:text :buttons)'."
  (let* ((w (max 24 (or width 72)))
         (inner (max 16 (- w 4)))
         (tbl (nnus-render-glyph-table gstyle))
         (spec (pcase kind
                 ('error '(warn-icon nnus-ui-banner-error error))
                 ('positive
                  '(certificate nnus-ui-banner-positive
                                nnus-ui-positive))
                 ('info '(feed-link nnus-ui-banner-info
                                    nnus-ui-info))
                 ('privacy
                  '(image-blocked nnus-ui-banner-warning
                                  nnus-ui-warning))
                 (_ '(warn-icon nnus-ui-banner-warning
                                nnus-ui-warning))))
         (gkey (nth 0 spec))
         (bg (nth 1 spec))
         (fg (nth 2 spec))
         (glyph (nnus-render-glyph gkey tbl))
         (gface (nnus-article-format--compose-face
                 (nnus-render-glyph-face fg gkey gstyle) bg))
         (tface (nnus-article-format--compose-face fg bg))
         (prefix-w (if (string-empty-p glyph) 0 (+ (string-width glyph) 1)))
         (wrapped (split-string
                   (nnus-render-wrap-text
                    (or text "") (max 12 (- inner prefix-w)))
                   "\n"))
         (b (nnus-article-format--make-builder))
         (buttons nil)
         (base-props '(read-only t front-sticky t))
         (first t)
         (act-str (when actions
                    (mapconcat #'car actions "  ")))
         (act-w (if act-str (string-width act-str) 0))
         (nlines (length wrapped))
         (idx 0))
    (dolist (ln wrapped)
      (let* ((is-last (= idx (1- nlines)))
             (used (+ (if first prefix-w 0) (string-width ln)))
             (inline-act (and is-last actions
                              (<= (+ used 2 act-w) inner))))
        (nnus-article-format--emit
         b " " (append '(face default) base-props))
        (nnus-article-format--emit
         b " " (append (list 'face bg) base-props))
        (when (and first (> prefix-w 0))
          (nnus-article-format--emit
           b glyph (append (list 'face gface) base-props))
          (nnus-article-format--emit
           b " " (append (list 'face bg) base-props)))
        (nnus-article-format--emit
         b ln (append (list 'face tface) base-props))
        (when inline-act
          (nnus-article-format--emit
           b "  " (append (list 'face bg) base-props))
          (let ((afirst t))
            (dolist (act actions)
              (unless afirst
                (nnus-article-format--emit
                 b "  " (append (list 'face bg) base-props)))
              (let ((p0 (cdr b)))
                (nnus-article-format--emit
                 b (nth 0 act)
                 (append (list 'face (nnus-article-format--compose-face
                                      'nnus-ui-accent bg))
                         base-props))
                (push (list p0 (cdr b) (nth 1 act) (nth 2 act))
                      buttons))
              (setq afirst nil))))
        (if graphic-p
            (nnus-article-format--emit-spacer
             b (nnus-render-align-right-spacer 1)
             (append (list 'face bg) base-props))
          (let ((pad (max 0 (- inner
                               (if inline-act (+ used 2 act-w) used)))))
            (nnus-article-format--emit
             b (make-string (1+ pad) ?\s)
             (append (list 'face bg) base-props))))
        (nnus-article-format--emit
         b " " (append '(face default) base-props))
        (nnus-article-format--emit b "\n" base-props)
        (when (and is-last actions (not inline-act))
          (nnus-article-format--emit
           b " " (append '(face default) base-props))
          (nnus-article-format--emit
           b " " (append (list 'face bg) base-props))
          (let ((afirst t)
                (aused 0))
            (dolist (act actions)
              (unless afirst
                (nnus-article-format--emit
                 b "  " (append (list 'face bg) base-props))
                (setq aused (+ aused 2)))
              (let ((p0 (cdr b)))
                (nnus-article-format--emit
                 b (nth 0 act)
                 (append (list 'face (nnus-article-format--compose-face
                                      'nnus-ui-accent bg))
                         base-props))
                (push (list p0 (cdr b) (nth 1 act) (nth 2 act))
                      buttons)
                (setq aused (+ aused (string-width (nth 0 act)))))
              (setq afirst nil))
            (if graphic-p
                (nnus-article-format--emit-spacer
                 b (nnus-render-align-right-spacer 1)
                 (append (list 'face bg) base-props))
              (let ((pad (max 0 (- inner aused))))
                (nnus-article-format--emit
                 b (make-string (1+ pad) ?\s)
                 (append (list 'face bg) base-props)))))
          (nnus-article-format--emit
           b " " (append '(face default) base-props))
          (nnus-article-format--emit b "\n" base-props))
        (setq first nil
              idx (1+ idx))))
    (list :text (nnus-article-format--build b)
          :buttons (nreverse buttons))))

(defun nnus-article-format-crypto-boundary
    (edge status label width gstyle graphic-p
          &optional detail-text expanded-p)
  "Render anti-spoofing cryptographic start or end boundary.
EDGE is `start' or `end'; STATUS is `good', `bad', or `unknown';
LABEL summarizes the signature or encryption state inside WIDTH
columns using GSTYLE and GRAPHIC-P.  Optional DETAIL-TEXT expands
inside the start band when EXPANDED-P is non-nil."
  (let* ((ascii-p (eq gstyle 'ascii))
         (kind (pcase status
                 ('good 'positive)
                 ('bad 'error)
                 (_ 'warning))))
    (if (eq edge 'end)
        (let* ((dash (if ascii-p "--" "──"))
               (msg (format "%s End of %s (content below is NOT signed) %s"
                            dash (or label "Protected Part") dash)))
          (nnus-article-format-banner
           kind msg width gstyle graphic-p nil))
      (let* ((toggle (if expanded-p
                         (if ascii-p "[- Details]" "[▾ Details]")
                       (if ascii-p "[+ Details]" "[▸ Details]")))
             (acts (when (and (stringp detail-text)
                              (not (string-empty-p detail-text)))
                     (list (list toggle 'nnus-crypto-toggle t))))
             (head (nnus-article-format-banner
                    kind (or label "Signed Part")
                    width gstyle graphic-p acts)))
        (if (and expanded-p (stringp detail-text)
                 (not (string-empty-p detail-text)))
            (let ((det (nnus-article-format-banner
                        'info detail-text width gstyle graphic-p nil)))
              (list :text (concat (plist-get head :text)
                                  (plist-get det :text))
                    :buttons (plist-get head :buttons)))
          head)))))

(defun nnus-article-format-attachment-pills
    (atts width gstyle _graphic-p)
  "Format multi-line soft-wrapped attachment jump pills for ATTS.
Wraps cleanly within WIDTH columns using GSTYLE pre-cached icons.
Returns plist `(:text STR :spans LIST-OF-(BEG END PID))'."
  (let* ((w (max 24 (or width 72)))
         (inner (max 16 (- w 4)))
         (tbl (nnus-render-glyph-table gstyle))
         (b (nnus-article-format--make-builder))
         (spans nil)
         (base-props '(read-only t front-sticky t))
         (col 0))
    (nnus-article-format--emit
     b "  " (append '(face default) base-props))
    (nnus-article-format--emit
     b "Attachments:"
     (append '(face nnus-article-attachment) base-props))
    (setq col (string-width "Attachments:"))
    (dolist (part atts)
      (let* ((pid (or (plist-get part :id) 0))
             (mime (or (plist-get part :mime) "part"))
             (name (or (plist-get part :name) mime))
             (bytes (or (plist-get part :bytes) 0))
             (enc-p (or (string-prefix-p "audio/" mime)
                        (string-prefix-p "video/" mime)))
             (gkey (if enc-p 'enclosure 'attachment))
             (glyph (nnus-render-glyph gkey tbl))
             (pill (format "[#%d %s (%s)]"
                           pid name (nnus-article-format-size bytes)))
             (item-w (+ (if (string-empty-p glyph)
                            0
                          (1+ (string-width glyph)))
                        (string-width pill))))
        (when (and (> col 0) (> (+ col 1 item-w) inner))
          (nnus-article-format--emit b "\n" base-props)
          (nnus-article-format--emit
           b "  " (append '(face default) base-props))
          (setq col 0))
        (when (> col 0)
          (nnus-article-format--emit
           b " " (append '(face default) base-props))
          (setq col (1+ col)))
        (let ((p0 (cdr b)))
          (unless (string-empty-p glyph)
            (nnus-article-format--emit
             b glyph
             (append (list 'face (nnus-render-glyph-face
                                  'nnus-article-attachment-pill
                                  gkey gstyle))
                     base-props))
            (nnus-article-format--emit
             b " " (append '(face nnus-article-attachment-pill)
                           base-props)))
          (nnus-article-format--emit
           b pill
           (append '(face nnus-article-attachment-pill) base-props))
          (push (list p0 (cdr b) pid) spans)
          (setq col (+ col item-w)))))
    (nnus-article-format--emit b "\n" base-props)
    (list :text (nnus-article-format--build b)
          :spans (nreverse spans))))

;;;; Prose, Attribution, Quote Bars, Diff, Code, and MIME Buttons

(defun nnus-article-format-attribution-line-p (line)
  "Return non-nil when LINE looks like a citation attribution lead-in."
  (when (stringp line)
    (let ((s (string-trim line)))
      (and (> (length s) 4)
           (< (length s) 180)
           (or (string-match-p
                "\\(?:wrote\\|writes\\|said\\|schrieb\\|a écrit\\):\\'"
                s)
               (string-match-p "写道[:：]\\'" s))))))

(defun nnus-article-format-extract-author (line)
  "Extract a short author name from attribution LINE, or nil."
  (when (nnus-article-format-attribution-line-p line)
    (let ((s (string-trim line)))
      (cond
       ((string-match
         ",\\s-*\\([^,<>\n]+?\\)\\s-*\\(?:<[^>]+>\\s-*\\)?\\(?:wrote\\|writes\\|said\\):\\'"
         s)
        (let ((who (string-trim (match-string 1 s))))
          (unless (string-empty-p who)
            (nnus-render-fit-width who 24))))
       ((string-match
         "\\`\\([^,<>\n]+?\\)\\s-*\\(?:wrote\\|writes\\|said\\):\\'"
         s)
        (let ((who (string-trim (match-string 1 s))))
          (unless (string-empty-p who)
            (nnus-render-fit-width who 24))))
       ((string-match "\\([^，, \t]+\\)\\s-*写道[:：]\\'" s)
        (nnus-render-fit-width (match-string 1 s) 24))
       (t nil)))))

(defun nnus-article-format-fold-label (part gstyle &optional author)
  "Return the enhanced collapsed summary label for PART in GSTYLE.
When AUTHOR is non-nil on a quote part, includes `Quoted from AUTHOR'."
  (let* ((ascii-p (eq gstyle 'ascii))
         (icon (if ascii-p "+" "▸"))
         (sep (if ascii-p " | " " · "))
         (kind (plist-get part :kind))
         (lines (or (plist-get part :lines) 0))
         (bytes (or (plist-get part :bytes) 0))
         (sz (nnus-article-format-size bytes))
         (mime (or (plist-get part :mime) "text/plain")))
    (if (equal kind "quote")
        (if (and (stringp author) (not (string-empty-p author)))
            (format "[%s Quoted from %s%s%d line%s%s%s%sRET]\n"
                    icon author sep lines (if (= lines 1) "" "s")
                    sep sz sep)
          (format "[%s %d quoted line%s%s%s%sRET]\n"
                  icon lines (if (= lines 1) "" "s") sep sz sep))
      (format "[%s %s %s (%d lines)%sRET to expand]\n"
              icon sz mime lines sep))))

(defun nnus-article-format-prose-width (width max-prose-width graphic-p)
  "Return prose wrap width inside WIDTH for MAX-PROSE-WIDTH and GRAPHIC-P.
Caps reading measure on graphic frames while leaving TTY full-width."
  (let ((inner (max 20 (- (max 24 (or width 72)) 4))))
    (if (and graphic-p (integerp max-prose-width) (> max-prose-width 0))
        (min inner max-prose-width)
      inner)))

(defun nnus-article-format--quote-face (depth)
  "Return the quote face corresponding to nesting DEPTH."
  (cond
   ((or (null depth) (<= depth 1)) 'nnus-article-quote-1)
   ((= depth 2) 'nnus-article-quote-2)
   (t 'nnus-article-quote-3)))

(defun nnus-article-format--quote-depth-and-body (line fallback-depth)
  "Parse leading `>' markers in LINE, returning `(DEPTH . BODY)'.
Uses FALLBACK-DEPTH when LINE carries no explicit `>' markers."
  (if (string-match "\\`[ \t]*\\(\\(?:>[ \t]*\\)+\\)\\(.*\\)\\'" line)
      (let* ((pfx (match-string 1 line))
             (body (match-string 2 line))
             (cnt 0))
        (dotimes (i (length pfx))
          (when (eq (aref pfx i) ?>)
            (setq cnt (1+ cnt))))
        (cons (max 1 cnt) body))
    (cons (max 1 (or fallback-depth 1)) line)))

(defun nnus-article-format--emit-quote-bars (b depth gstyle base-props)
  "Emit DEPTH tiered vertical quote bars into builder B for GSTYLE.
BASE-PROPS attaches read-only metadata."
  (let* ((bars (min 6 (max 1 depth)))
         (bar-g (nnus-render-glyph
                 'quote-bar (nnus-render-glyph-table gstyle))))
    (dotimes (i bars)
      (let ((face (nnus-article-format--quote-face (1+ i))))
        (nnus-article-format--emit
         b (concat bar-g " ")
         (append (list 'face face) base-props))))))

(defun nnus-article-format-prose (part ctx)
  "Format prose, quote, signature, or notice PART according to CTX.
CTX carries `:width', `:max-prose-width', `:quote-bar', `:gstyle',
`:graphic-p', `:highlight-citation', `:highlight-signature',
`:proportional-fonts', `:buttonize-body', `:attribution-author', and
`:next-is-quote'.  Returns `(:text :fold-beg :fold-end :body-start)'."
  (let* ((kind (plist-get part :kind))
         (collapsed (plist-get part :collapsed))
         (collapsible (plist-get part :collapsible))
         (text (or (plist-get part :text) ""))
         (w (max 24 (or (plist-get ctx :width) 72)))
         (graphic-p (plist-get ctx :graphic-p))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (measure (nnus-article-format-prose-width
                   w (plist-get ctx :max-prose-width) graphic-p))
         (b (nnus-article-format--make-builder))
         (base-props (list 'nnus-part-id (plist-get part :id)
                           'read-only t 'front-sticky t)))
    (if collapsed
        (let ((lbl (nnus-article-format-fold-label
                    part gstyle (plist-get ctx :attribution-author))))
          (nnus-article-format--emit
           b "  " (append '(face default) base-props))
          (let ((fbeg (cdr b)))
            (nnus-article-format--emit
             b (string-trim-right lbl "\n")
             (append '(face nnus-article-fold) base-props))
            (let ((fend (cdr b)))
              (nnus-article-format--emit b "\n" base-props)
              (list :text (nnus-article-format--build b)
                    :fold-beg fbeg
                    :fold-end fend
                    :body-start fend))))
      (let ((fbeg nil)
            (fend nil)
            (body-start 0))
        (when (and collapsible (plist-get ctx :buttonize-body))
          (nnus-article-format--emit
           b "  " (append '(face default) base-props))
          (setq fbeg (cdr b))
          (nnus-article-format--emit
           b "[- fold]"
           (append '(face nnus-article-fold) base-props))
          (setq fend (cdr b))
          (nnus-article-format--emit b "\n" base-props))
        (setq body-start (cdr b))
        (cond
         ((and (equal kind "quote")
               graphic-p
               (plist-get ctx :quote-bar)
               (plist-get ctx :highlight-citation))
          (let ((raw-lines (split-string (string-trim-right text "\n")
                                         "\n"))
                (part-depth (or (plist-get part :depth) 1)))
            (dolist (rln raw-lines)
              (let* ((parsed (nnus-article-format--quote-depth-and-body
                              rln part-depth))
                     (d (car parsed))
                     (body (cdr parsed))
                     (bar-w (* 2 (min 6 d)))
                     (wrap-w (max 16 (- measure bar-w)))
                     (wlines (split-string
                              (nnus-render-wrap-text body wrap-w) "\n"))
                     (qface (nnus-article-format--quote-face d)))
                (dolist (wl wlines)
                  (nnus-article-format--emit
                   b "  " (append '(face default) base-props))
                  (nnus-article-format--emit-quote-bars
                   b d gstyle base-props)
                  (nnus-article-format--emit
                   b wl (append (list 'face qface) base-props))
                  (nnus-article-format--emit b "\n" base-props))))))
         (t
          (let* ((prefix (if (equal kind "quote") 'quote nil))
                 (wrapped (nnus-render-wrap-text
                           (string-trim-right text "\n")
                           measure prefix))
                 (lines (split-string wrapped "\n"))
                 (face (pcase kind
                         ("quote"
                          (if (plist-get ctx :highlight-citation)
                              (nnus-article-format--quote-face
                               (plist-get part :depth))
                            'default))
                         ("signature"
                          (if (plist-get ctx :highlight-signature)
                              'nnus-article-signature
                            'default))
                         ("html-text"
                          (if (plist-get ctx :proportional-fonts)
                              'nnus-article-html-proportional
                            'default))
                         ("notice" 'nnus-article-notice)
                         (_ 'default)))
                 (last-nonempty nil)
                 (idx 0))
            (when (and (equal kind "text")
                       (plist-get ctx :next-is-quote))
              (dolist (ln lines)
                (unless (string-empty-p (string-trim ln))
                  (setq last-nonempty idx))
                (setq idx (1+ idx))))
            (setq idx 0)
            (dolist (ln lines)
              (let ((lface
                     (if (and (eql idx last-nonempty)
                              (nnus-article-format-attribution-line-p ln))
                         'nnus-article-cite-attribution
                       face)))
                (nnus-article-format--emit
                 b "  " (append '(face default) base-props))
                (nnus-article-format--emit
                 b ln (append (list 'face lface) base-props))
                (nnus-article-format--emit b "\n" base-props))
              (setq idx (1+ idx))))))
        (list :text (nnus-article-format--build b)
              :fold-beg fbeg
              :fold-end fend
              :body-start body-start)))))

(defun nnus-article-format--diff-line-face (line)
  "Return the unified diff face for LINE."
  (cond
   ((or (string-prefix-p "diff --git " line)
        (string-prefix-p "--- " line)
        (string-prefix-p "+++ " line))
    'diff-file-header)
   ((string-prefix-p "index " line) 'diff-header)
   ((string-prefix-p "@@ " line) 'diff-hunk-header)
   ((string-prefix-p "+" line) 'diff-added)
   ((string-prefix-p "-" line) 'diff-removed)
   (t 'nnus-article-code)))

(defun nnus-article-format-verbatim (part ctx)
  "Format verbatim diff, code, or raw source PART according to CTX.
Respects `:max-diff-fontify-lines', `:graphic-p', `:gstyle', and
`:width'.  Returns `(:text :fold-beg :fold-end)'."
  (let* ((kind (plist-get part :kind))
         (collapsed (plist-get part :collapsed))
         (wrapped-p (plist-get part :code-wrapped))
         (text (or (plist-get part :text) ""))
         (w (max 24 (or (plist-get ctx :width) 72)))
         (inner (max 16 (- w 4)))
         (graphic-p (plist-get ctx :graphic-p))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (limit (or (plist-get ctx :max-diff-fontify-lines) 2000))
         (b (nnus-article-format--make-builder))
         (base-props (list 'nnus-part-id (plist-get part :id)
                           'read-only t 'front-sticky t)))
    (if collapsed
        (let ((lbl (nnus-article-format-fold-label part gstyle nil)))
          (nnus-article-format--emit
           b "  " (append '(face default) base-props))
          (let ((fbeg (cdr b)))
            (nnus-article-format--emit
             b (string-trim-right lbl "\n")
             (append '(face nnus-article-fold) base-props))
            (let ((fend (cdr b)))
              (nnus-article-format--emit b "\n" base-props)
              (list :text (nnus-article-format--build b)
                    :fold-beg fbeg
                    :fold-end fend))))
      (let* ((body (if wrapped-p
                       (nnus-render-wrap-text
                        (string-trim-right text "\n")
                        inner "↪ ")
                     (string-trim-right text "\n")))
             (lines (split-string body "\n"))
             (code-bg (and graphic-p (equal kind "code")
                           'nnus-article-code-block))
             (is-diff (equal kind "diff"))
             (count 0))
        (dolist (ln lines)
          (let* ((df (when is-diff
                       (if (< count limit)
                           (nnus-article-format--diff-line-face ln)
                         'nnus-article-code)))
                 (band-bg (cond
                           (code-bg code-bg)
                           ((and graphic-p is-diff
                                 (memq df '(diff-file-header
                                            diff-hunk-header
                                            diff-added
                                            diff-removed)))
                            df)
                           (t nil)))
                 (lface (cond
                         (is-diff df)
                         (code-bg (nnus-article-format--compose-face
                                   'nnus-article-code code-bg))
                         (t 'nnus-article-code))))
            (nnus-article-format--emit
             b " " (append '(face default) base-props))
            (nnus-article-format--emit
             b " " (append (list 'face (or band-bg 'default))
                           base-props))
            (nnus-article-format--emit
             b ln (append (list 'face lface) base-props))
            (when band-bg
              (nnus-article-format--emit-spacer
               b (nnus-render-align-right-spacer 1)
               (append (list 'face band-bg) base-props))
              (nnus-article-format--emit
               b " " (append '(face default) base-props)))
            (nnus-article-format--emit b "\n" base-props)
            (setq count (1+ count))))
        (list :text (nnus-article-format--build b)
              :fold-beg nil
              :fold-end nil)))))

(defun nnus-article-format-mime-button (part width gstyle _graphic-p)
  "Format clickable MIME part button for PART within WIDTH and GSTYLE.
Adds pre-cached leading icons and IMAP undownloaded placeholder hints.
Returns plist `(:text STR :btn-start POS :btn-end POS)'."
  (let* ((w (max 24 (or width 72)))
         (inner (max 16 (- w 4)))
         (tbl (nnus-render-glyph-table gstyle))
         (pid (or (plist-get part :id) 0))
         (mime (or (plist-get part :mime) "application/octet-stream"))
         (name (plist-get part :name))
         (bytes (or (plist-get part :bytes) 0))
         (undown (eq (plist-get part :undownloaded) t))
         (enc-p (or (string-prefix-p "audio/" mime)
                    (string-prefix-p "video/" mime)))
         (gkey (cond
                (undown 'cloud-download)
                (enc-p 'enclosure)
                (t 'attachment)))
         (gfg (if undown 'nnus-ui-warning 'nnus-ui-info))
         (glyph (nnus-render-glyph gkey tbl))
         (sz (nnus-article-format-size bytes))
         (label (if (and (stringp name) (not (string-empty-p name)))
                    (format "[%d. %s; %s (%s)]" pid mime name sz)
                  (format "[%d. %s (%s)]" pid mime sz)))
         (wrapped (nnus-render-wrap-text label (max 16 (- inner 2))))
         (b (nnus-article-format--make-builder))
         (ro-props '(read-only t front-sticky t))
         (btn-props (list 'nnus-part-id pid
                          'nnus-mime-part part
                          'read-only t 'front-sticky t))
         (btn-start 0)
         (btn-end 0))
    (nnus-article-format--emit
     b "  " (append '(face default) ro-props))
    (unless (string-empty-p glyph)
      (nnus-article-format--emit
       b glyph
       (append (list 'face (nnus-render-glyph-face gfg gkey gstyle))
               ro-props))
      (nnus-article-format--emit
       b " " (append '(face default) ro-props)))
    (setq btn-start (cdr b))
    (nnus-article-format--emit
     b wrapped (append '(face nnus-article-mime-button) btn-props))
    (setq btn-end (cdr b))
    (when undown
      (let ((sep (if (eq gstyle 'ascii) " | " " · ")))
        (nnus-article-format--emit
         b (concat sep "not downloaded (A C to fetch)")
         (append '(face nnus-ui-warning) ro-props))))
    (nnus-article-format--emit b "\n" ro-props)
    (list :text (nnus-article-format--build b)
          :btn-start btn-start
          :btn-end btn-end)))

;;;; Active Washing Summary and Adaptive Article Header-Line Spec

(defun nnus-article-format-wash-summary (wash)
  "Return compact active washing badge `W:...' for WASH plist, or nil."
  (when wash
    (let ((tags nil))
      (when (member (plist-get wash :hide_citation)
                    '("all" "maybe" "followups"))
        (push "cite" tags))
      (when (eq (plist-get wash :signature_hide) t)
        (push "sig" tags))
      (when (eq (plist-get wash :hide_pem) t)
        (push "pem" tags))
      (when (eq (plist-get wash :strip_banner) t)
        (push "ban" tags))
      (when (eq (plist-get wash :hide_list_identifiers) t)
        (push "list" tags))
      (when (integerp (plist-get wash :caesar))
        (push (format "rot%d" (plist-get wash :caesar)) tags))
      (when (or (eq (plist-get wash :outlook_unwrap) t)
                (eq (plist-get wash :outlook_citation) t))
        (push "deug" tags))
      (when (eq (plist-get wash :ansi) t)
        (push "ansi" tags))
      (when (eq (plist-get wash :all_blank_lines) t)
        (push "blanks" tags))
      (when (plist-get wash :date)
        (push (format "date:%s" (plist-get wash :date)) tags))
      (when tags
        (concat "W:" (mapconcat #'identity (nreverse tags) ","))))))

(defun nnus-article-format-header-line-spec (ctx)
  "Build structured two-zone header-line plist for Article from CTX.
CTX carries `:raw-p', `:html-source-p', `:headers-mode', `:loading-p',
`:subject', `:aid', `:suspicious-p', `:offline-p', `:wash',
`:server-kind', `:html-renderer', `:charset', `:prefer',
`:att-count', `:enc-count', `:undownloaded-p', `:group-name',
`:unread', `:standalone-p', `:date-epoch', `:pos-label', and
`:gstyle'."
  (let* ((raw-p (plist-get ctx :raw-p))
         (hsrc-p (plist-get ctx :html-source-p))
         (hmode (plist-get ctx :headers-mode))
         (loading-p (plist-get ctx :loading-p))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (ascii-p (eq gstyle 'ascii))
         (sep (if ascii-p " | " " · "))
         (act-val (cond
                   (loading-p "Loading")
                   (raw-p "Raw")
                   (hsrc-p "HTML Src")
                   ((eq hmode 'all)
                    (if ascii-p "Article | All" "Article · All"))
                   (t "Article")))
         (act-face (cond
                    ((or loading-p raw-p) 'nnus-ui-warning)
                    (t 'nnus-header-line-action)))
         (subj (plist-get ctx :subject))
         (aid (plist-get ctx :aid))
         (info-val (cond
                    ((and (stringp subj) (not (string-empty-p subj)))
                     subj)
                    (aid (format "Article #%d" aid))
                    (t "No article")))
         (extras nil)
         (wash-s (nnus-article-format-wash-summary
                  (plist-get ctx :wash)))
         (skind (plist-get ctx :server-kind))
         (hren (plist-get ctx :html-renderer))
         (cs (plist-get ctx :charset))
         (pref (plist-get ctx :prefer))
         (att-cnt (or (plist-get ctx :att-count) 0))
         (enc-cnt (or (plist-get ctx :enc-count) 0))
         (gname (plist-get ctx :group-name))
         (unread (plist-get ctx :unread))
         (epoch (plist-get ctx :date-epoch))
         (date-s (and (integerp epoch) (> epoch 0)
                      (nnus-render-format-date epoch 'smart)))
         (pos-s (or (plist-get ctx :pos-label) "All"))
         (stats-wide (if date-s (concat date-s sep pos-s) pos-s))
         (stats-narrow (or date-s pos-s)))
    (when (plist-get ctx :suspicious-p)
      (push (list 2 (if ascii-p "! Header" "⚠ Header") 'nnus-ui-warning)
            extras))
    (when (plist-get ctx :offline-p)
      (push (list 2 "offline" 'nnus-ui-warning) extras))
    (when wash-s
      (push (list 4 wash-s 'nnus-header-line-extra) extras))
    (when (equal skind "feed")
      (push (list 4 "Feed" 'nnus-ui-info) extras))
    (when hren
      (let ((hlbl (pcase hren
                    ('webkit (if ascii-p "HTML:WebKit" "HTML·WebKit"))
                    ('shr (if ascii-p "HTML:shr" "HTML·shr"))
                    ('source (if ascii-p "HTML:Src" "HTML·Src"))
                    (_ (if ascii-p "HTML:Text" "HTML·Text")))))
        (push (list 6 hlbl (if (eq hren 'webkit)
                               'nnus-ui-accent
                             'nnus-ui-info))
              extras)))
    (when (and (stringp cs) (not (string-empty-p cs)))
      (push (list 6 (concat "charset:" cs) 'nnus-header-line-extra)
            extras))
    (when (and (sequencep pref) (> (length pref) 0)
               (equal (elt pref 0) "text/html"))
      (push (list 6 "prefer:html" 'nnus-header-line-extra) extras))
    (when (> enc-cnt 0)
      (push (list 8 (format "%d enc" enc-cnt) 'nnus-ui-info) extras))
    (when (> att-cnt 0)
      (push (list 8 (format "%d att" att-cnt) 'nnus-ui-info) extras))
    (when (plist-get ctx :undownloaded-p)
      (push (list 8 "IMAP partial" 'nnus-ui-warning) extras))
    (when (and (stringp gname) (not (string-empty-p gname)))
      (let ((glbl (if (integerp unread)
                      (format "%s%s%su"
                              (nnus-render-abbreviate-group
                               gname 22 ascii-p)
                              sep
                              (nnus-render-compact-count unread))
                    (nnus-render-abbreviate-group
                     gname 24 ascii-p))))
        (push (list 10 glbl 'nnus-ui-muted :standalone-only t) extras)))
    (list :action-label ""
          :action-value act-val
          :action-face act-face
          :info-label "Subject:"
          :info-value info-val
          :extras (nreverse extras)
          :standalone-p (plist-get ctx :standalone-p)
          :stats-wide stats-wide
          :stats-narrow stats-narrow
          :style gstyle)))

(provide 'nnus-article-format)
;;; nnus-article-format.el ends here
