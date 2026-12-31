;;; nnus-article-html.el --- HTML routing and xwidget-webkit for nnus -*- lexical-binding: t; -*-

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

;; Three-tier HTML rendering router (`webkit', `shr', `text', plus
;; `source' and external browser) and embedded `xwidget-webkit'
;; lifecycle manager for `*nnus-article*'.
;;
;; All `xwidget' calls are strictly gated on graphic frames and
;; `(featurep 'xwidget-internal)', degrading seamlessly to Emacs
;; built-in `shr' or daemon-rendered plain text on TTY or Emacs builds
;; without XWIDGETS.  Dynamic CSS variables are derived live from the
;; active Emacs theme via `color-blend' with zero hardcoded color
;; palettes, while supporting a per-article light-paper escape hatch.
;; Every mounted `xwidget' clears its query-on-exit flag, intercepts
;; external link navigation via `decide-policy' into `browse-url', and
;; is deterministically killed and reaped on article switch, refresh,
;; renderer change, buffer kill, and exit.

;;; Code:

(require 'browse-url)
(require 'cl-lib)
(require 'color)
(require 'nnus-article-format)
(require 'nnus-faces)
(require 'nnus-render)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

(declare-function libxml-parse-html-region "xml.c"
                  (start end &optional base-url discard-comments))
(declare-function shr-insert-document "shr" (dom))
(declare-function xwidget-insert "xwidget"
                  (pos type title width height &optional args))
(declare-function xwidget-live-p "xwidget" (xwidget))
(declare-function kill-xwidget "xwidget" (xwidget))
(declare-function xwidget-delete-zombies "xwidget" ())
(declare-function get-buffer-xwidgets "xwidget" (buffer))
(declare-function set-xwidget-query-on-exit-flag "xwidget"
                  (xwidget flag))
(declare-function xwidget-resize "xwidget"
                  (xwidget new-width new-height))
(declare-function xwidget-put "xwidget" (xwidget prop value))
(declare-function xwidget-get "xwidget" (xwidget prop))
(declare-function xwidget-webkit-load-html "xwidget"
                  (xwidget html &optional base-url))
(declare-function xwidget-webkit-goto-uri "xwidget" (xwidget uri))
(declare-function xwidget-webkit-execute-script "xwidget"
                  (xwidget script &optional callback))

(defvar shr-width)
(defvar shr-inhibit-images)
(defvar shr-use-fonts)

;;;; Buffer-local Mounted Xwidget Registry

(defvar-local nnus-article-html--xwidgets nil
  "List of live embedded `xwidget' metadata plists for current buffer.")

(defvar nnus-article-html--max-webkit-bytes (* 2 1024 1024)
  "Maximum HTML byte size eligible for automatic `xwidget-webkit'.")

;;;; Capability Probes and Three-Tier Routing

(defun nnus-article-html-webkit-available-p (&optional frame)
  "Return non-nil when `xwidget-webkit' is usable on FRAME."
  (and (display-graphic-p frame)
       (featurep 'xwidget-internal)
       (require 'xwidget nil t)
       (fboundp 'xwidget-insert)
       t))

(defun nnus-article-html-shr-available-p ()
  "Return non-nil when Emacs built-in `shr' + `libxml2' are usable."
  (and (fboundp 'libxml-available-p)
       (libxml-available-p)
       (require 'shr nil t)
       t))

(defun nnus-article-html-choose-renderer
    (part pref-opt &optional raw-p html-src-p frame)
  "Choose effective HTML renderer symbol for PART under PREF-OPT.
Returns one of `webkit', `shr', `text', or `source'.  RAW-P and
HTML-SRC-P force `source'; non-graphic FRAME degrades to `text'."
  (cond
   ((or raw-p html-src-p (eq pref-opt 'source)) 'source)
   ((not (display-graphic-p frame)) 'text)
   ((eq pref-opt 'text) 'text)
   ((eq pref-opt 'shr)
    (if (nnus-article-html-shr-available-p) 'shr 'text))
   ((eq pref-opt 'webkit)
    (cond
     ((nnus-article-html-webkit-available-p frame) 'webkit)
     ((nnus-article-html-shr-available-p) 'shr)
     (t 'text)))
   (t
    ;; `auto' heuristic: rich layout -> webkit; simple -> shr/text.
    (let* ((meta (plist-get part :html-meta))
           (rich (and meta (eq (plist-get meta :rich) t)))
           (bytes (or (plist-get part :bytes) 0)))
      (cond
       ((and rich
             (<= bytes nnus-article-html--max-webkit-bytes)
             (nnus-article-html-webkit-available-p frame))
        'webkit)
       ((and meta (nnus-article-html-shr-available-p))
        'shr)
       (t 'text))))))

(defun nnus-article-html-block-remote-p
    (block-opt server-kind per-article-override)
  "Return non-nil when remote HTML images must be blocked.
PER-ARTICLE-OVERRIDE is `allow', `block', or nil.  BLOCK-OPT is t,
nil, or `feed-only-allow'; SERVER-KIND identifies the source backend."
  (cond
   ((eq per-article-override 'allow) nil)
   ((eq per-article-override 'block) t)
   ((null block-opt) nil)
   ((eq block-opt 'feed-only-allow)
    (not (equal server-kind "feed")))
   (t t)))

;;;; Theme-Derived Dynamic CSS (Zero Hardcoded Palette)

(defun nnus-article-html--rgb-luminance (rgb)
  "Return perceived relative luminance (0.0..1.0) for RGB triple."
  (if (and (consp rgb) (= (length rgb) 3))
      (+ (* 0.2126 (nth 0 rgb))
         (* 0.7152 (nth 1 rgb))
         (* 0.0722 (nth 2 rgb)))
    1.0))

(defun nnus-article-html-dark-frame-p (&optional frame)
  "Return non-nil when FRAME currently uses a dark background theme."
  (let ((mode (frame-parameter frame 'background-mode)))
    (cond
     ((eq mode 'dark) t)
     ((eq mode 'light) nil)
     (t
      (let* ((bg (face-background 'default frame t))
             (rgb (and (stringp bg) (color-name-to-rgb bg))))
        (and rgb (< (nnus-article-html--rgb-luminance rgb) 0.45)))))))

(defun nnus-article-html--color-hex (color-name fallback-name)
  "Resolve COLOR-NAME (or FALLBACK-NAME) to a CSS `#rrggbb' string."
  (let* ((cand (and (stringp color-name)
                    (not (string-prefix-p "unspecified" color-name))
                    color-name))
         (rgb (or (and cand (color-name-to-rgb cand))
                  (color-name-to-rgb fallback-name))))
    (if rgb
        (apply #'color-rgb-to-hex (append rgb '(2)))
      fallback-name)))

(defun nnus-article-html--blend-hex (fg-hex bg-hex ratio)
  "Blend FG-HEX into BG-HEX by RATIO and return a CSS `#rrggbb' hex."
  (let ((fr (and (stringp fg-hex) (color-name-to-rgb fg-hex)))
        (br (and (stringp bg-hex) (color-name-to-rgb bg-hex))))
    (if (and fr br (fboundp 'color-blend))
        (apply #'color-rgb-to-hex
               (append (color-blend fr br ratio) '(2)))
      bg-hex)))

(defun nnus-article-html-build-css (&optional paper-p frame)
  "Generate live theme CSS for embedded HTML on FRAME.
Derives every color dynamically from active Emacs faces without
hardcoded color palettes.  When PAPER-P is non-nil on a dark frame,
builds a high-contrast light-paper stylesheet for white-background
newsletters."
  (let* ((dark-p (and (not paper-p)
                      (nnus-article-html-dark-frame-p frame)))
         (use-paper (and paper-p
                         (nnus-article-html-dark-frame-p frame)))
         (bg (if use-paper
                 (nnus-article-html--color-hex "white" "white")
               (nnus-article-html--color-hex
                (face-background 'default frame t) "white")))
         (fg (if use-paper
                 (nnus-article-html--color-hex "black" "black")
               (nnus-article-html--color-hex
                (face-foreground 'default frame t) "black")))
         (muted (if use-paper
                    (nnus-article-html--color-hex "gray35" "black")
                  (nnus-article-html--color-hex
                   (face-foreground 'shadow frame t) fg)))
         (link (if use-paper
                   (nnus-article-html--color-hex "blue3" "blue")
                 (nnus-article-html--color-hex
                  (face-foreground 'link frame t) fg)))
         (accent (if use-paper
                     (nnus-article-html--color-hex "purple4" "blue")
                   (nnus-article-html--color-hex
                    (face-foreground 'font-lock-keyword-face frame t)
                    link)))
         (ok (nnus-article-html--color-hex
              (face-foreground 'success frame t) fg))
         (warn (nnus-article-html--color-hex
                (face-foreground 'warning frame t) fg))
         (border (nnus-article-html--blend-hex muted bg 0.28))
         (surf5 (nnus-article-html--blend-hex fg bg 0.05))
         (surf9 (nnus-article-html--blend-hex fg bg 0.09))
         (scheme (if dark-p "dark" "light"))
         (dark-override
          (if dark-p
              (concat
               "body, table, td, th, div, section, article { "
               "background-color: transparent !important; "
               "color: var(--nnus-fg) !important; }\n")
            "")))
    (concat
     ":root {\n"
     (format "  color-scheme: %s;\n" scheme)
     (format "  --nnus-bg: %s;\n" bg)
     (format "  --nnus-fg: %s;\n" fg)
     (format "  --nnus-muted: %s;\n" muted)
     (format "  --nnus-link: %s;\n" link)
     (format "  --nnus-accent: %s;\n" accent)
     (format "  --nnus-ok: %s;\n" ok)
     (format "  --nnus-warn: %s;\n" warn)
     (format "  --nnus-border: %s;\n" border)
     (format "  --nnus-surf-5: %s;\n" surf5)
     (format "  --nnus-surf-9: %s;\n" surf9)
     "}\n"
     "html, body {\n"
     "  margin: 0; padding: 10px 14px;\n"
     "  background: var(--nnus-bg);\n"
     "  color: var(--nnus-fg);\n"
     "  font-family: system-ui, -apple-system, sans-serif;\n"
     "  font-size: 14px; line-height: 1.55;\n"
     "  overflow-wrap: anywhere;\n"
     "}\n"
     dark-override
     "a { color: var(--nnus-link); text-decoration: underline; }\n"
     "img { max-width: 100%; height: auto; }\n"
     "blockquote {\n"
     "  margin: 0.6em 0; padding: 0.2em 0.9em;\n"
     "  border-left: 3px solid var(--nnus-accent);\n"
     "  color: var(--nnus-muted);\n"
     "}\n"
     "pre, code {\n"
     "  background: var(--nnus-surf-5);\n"
     "  font-family: monospace; font-size: 0.92em;\n"
     "  border-radius: 3px;\n"
     "}\n"
     "pre { padding: 8px 10px; overflow-x: auto; }\n"
     "table {\n"
     "  border-collapse: collapse; max-width: 100%;\n"
     "  margin: 0.6em 0;\n"
     "}\n"
     "th, td {\n"
     "  border: 1px solid var(--nnus-border);\n"
     "  padding: 5px 8px; text-align: left;\n"
     "}\n"
     "th { background: var(--nnus-surf-9); }\n"
     ".nnus-img-placeholder {\n"
     "  display: inline-block; margin: 4px 0; padding: 3px 8px;\n"
     "  border: 1px dashed var(--nnus-border);\n"
     "  background: var(--nnus-surf-5); color: var(--nnus-muted);\n"
     "  font-size: 0.88em; border-radius: 3px;\n"
     "}\n")))

(defun nnus-article-html-inject-css (html css)
  "Inject stylesheet CSS cleanly into sanitized HTML document string."
  (let* ((raw (or html ""))
         (style-tag (concat "<style id=\"nnus-theme-css\">\n"
                            css
                            "</style>\n")))
    (cond
     ((let ((case-fold-search t))
        (string-match "</head>" raw))
      (concat (substring raw 0 (match-beginning 0))
              style-tag
              (substring raw (match-beginning 0))))
     ((let ((case-fold-search t))
        (string-match "<body\\b[^>]*>" raw))
      (concat (substring raw 0 (match-beginning 0))
              "<head>" style-tag "</head>"
              (substring raw (match-beginning 0))))
     (t
      (concat "<!DOCTYPE html><html><head>"
              style-tag
              "</head><body>" raw "</body></html>")))))

;;;; Inline HTML Switcher Toolbar and Privacy Banner

(defun nnus-article-html--switcher-items (graphic-p narrow-p webkit-ok shr-ok)
  "Return inline HTML switcher item list for display capabilities.
GRAPHIC-P, NARROW-P, WEBKIT-OK, and SHR-OK select labels and targets."
  (cond
   ((not graphic-p)
    (list (list 'text "Text") (list 'source "Source") (list 'ext "Ext")))
   (narrow-p
    (delq nil
          (list (when webkit-ok '(webkit "Web"))
                (when shr-ok '(shr "shr"))
                '(text "Txt") '(source "Src") '(ext "Ext"))))
   (t
    (delq nil
          (list (when webkit-ok '(webkit "WebKit"))
                (when shr-ok '(shr "shr"))
                '(text "Text") '(source "Source") '(ext "Ext"))))))

(defun nnus-article-html--switcher-rhs (graphic-p dark-p active paper-p)
  "Return right-side HTML switcher chip `(ACTION LABEL FACE)' or nil.
GRAPHIC-P, DARK-P, ACTIVE renderer, and PAPER-P choose the toggle."
  (cond
   ((not graphic-p)
    (list nil "[TTY: text fallback]" 'nnus-ui-muted))
   ((and dark-p (eq active 'webkit))
    (if paper-p
        (list 'paper "[Theme dark]" 'nnus-ui-info)
      (list 'paper "[Light paper]" 'nnus-ui-info)))
   (t nil)))

(defun nnus-article-html--emit-switcher-rhs
    (b rhs-spec cur-w inner graphic-p gstyle bg base-props buttons)
  "Emit right-side chip RHS-SPEC or trailing pad into builder B.
CUR-W, INNER, GRAPHIC-P, GSTYLE, BG, BASE-PROPS, and BUTTONS track
visual columns and accumulate button spans.  Returns updated BUTTONS."
  (let* ((rhs-txt (and rhs-spec (nth 1 rhs-spec)))
         (rhs-w (if rhs-txt
                    (nnus-render-visual-width rhs-txt gstyle)
                  0)))
    (if (and rhs-txt (<= (+ cur-w 2 rhs-w) inner))
        (progn
          (if graphic-p
              (nnus-render-emit-spacer
               b (nnus-render-align-right-spacer (+ 2 rhs-w))
               (append (list 'face bg) base-props))
            (nnus-render-emit
             b (make-string (max 1 (- inner cur-w rhs-w)) ?\s)
             (append (list 'face bg) base-props)))
          (let ((p0 (cdr b)))
            (nnus-render-emit
             b rhs-txt
             (append (list 'face (list (nth 2 rhs-spec) bg)) base-props))
            (when (car rhs-spec)
              (push (list p0 (cdr b) 'nnus-html-action (car rhs-spec))
                    buttons)))
          (nnus-render-emit b " " (append (list 'face bg) base-props)))
      (if graphic-p
          (nnus-render-emit-spacer
           b (nnus-render-align-right-spacer 1)
           (append (list 'face bg) base-props))
        (nnus-render-emit
         b (make-string (max 1 (1+ (- inner cur-w))) ?\s)
         (append (list 'face bg) base-props)))))
  buttons)

(defun nnus-article-html-switcher-bar (ctx)
  "Render 1-line inline HTML renderer switcher toolbar from CTX.
CTX carries `:active' (`webkit', `shr', `text', `source'), `:width',
`:gstyle', `:graphic-p', `:webkit-ok', `:shr-ok', `:dark-p',
`:paper-p', and `:part-id'.  Returns `(:text STR :buttons SPANS)'."
  (let* ((w (max 8 (or (plist-get ctx :width) 72)))
         (inner (max 4 (- w 4)))
         (gstyle (or (plist-get ctx :gstyle)
                     (nnus-render-effective-glyph-style)))
         (ascii-p (eq gstyle 'ascii))
         (graphic-p (plist-get ctx :graphic-p))
         (active (or (plist-get ctx :active) 'text))
         (narrow-p (< inner 54))
         (bg 'nnus-article-html-bar)
         (gkey (pcase active
                 ('webkit 'html-webkit)
                 ('source 'html-source)
                 (_ 'html-text)))
         (glyph (nnus-render-glyph gkey (nnus-render-glyph-table gstyle)))
         (sep (if narrow-p "|" " | "))
         (sep-w (string-width sep))
         (items (nnus-article-html--switcher-items
                 graphic-p narrow-p
                 (plist-get ctx :webkit-ok) (plist-get ctx :shr-ok)))
         (rhs-spec (nnus-article-html--switcher-rhs
                    graphic-p (plist-get ctx :dark-p)
                    active (plist-get ctx :paper-p)))
         (base-props (list 'nnus-part-id (plist-get ctx :part-id)
                           'read-only t 'front-sticky t))
         (b (nnus-render-make-builder))
         (buttons nil)
         (cur-w 0)
         (first t))
    (nnus-render-emit b " " (append '(face default) base-props))
    (nnus-render-emit b " " (append (list 'face bg) base-props))
    (unless (string-empty-p glyph)
      (let ((gw (1+ (nnus-render-glyph-cells gkey gstyle))))
        (when (< (+ cur-w gw 4) inner)
          (nnus-render-emit
           b glyph
           (append (list 'face (list (nnus-render-glyph-face
                                      'nnus-ui-accent gkey gstyle)
                                     bg))
                   base-props))
          (nnus-render-emit b " " (append (list 'face bg) base-props))
          (setq cur-w (+ cur-w gw)))))
    (let ((pfx (if narrow-p "[" (if ascii-p "[HTML: " "[HTML · "))))
      (nnus-render-emit
       b pfx (append (list 'face (list 'nnus-ui-muted bg)) base-props))
      (setq cur-w (+ cur-w (nnus-render-visual-width pfx gstyle))))
    (dolist (it items)
      (let* ((sym (car it))
             (lbl (concat (cadr it) (if (eq sym active) "*" "")))
             (lw (nnus-render-visual-width lbl gstyle))
             (need (+ (if first 0 sep-w) lw 1)))
        (when (and (not first) (> (+ cur-w need) inner))
          (if graphic-p
              (nnus-render-emit-spacer
               b (nnus-render-align-right-spacer 1)
               (append (list 'face bg) base-props))
            (nnus-render-emit
             b (make-string (max 1 (1+ (- inner cur-w))) ?\s)
             (append (list 'face bg) base-props)))
          (nnus-render-emit b "\n" (append '(face default) base-props))
          (nnus-render-emit b " " (append '(face default) base-props))
          (nnus-render-emit b " " (append (list 'face bg) base-props))
          (setq cur-w 0
                first t))
        (unless first
          (nnus-render-emit
           b sep (append (list 'face (list 'nnus-ui-muted bg)) base-props))
          (setq cur-w (+ cur-w sep-w)))
        (let* ((fit-lbl (if (> (+ cur-w lw 1) inner)
                            (nnus-render-fit-width
                             lbl (max 1 (- inner cur-w 1)) ascii-p)
                          lbl))
               (face (if (eq sym active)
                         (list 'bold 'nnus-ui-accent bg)
                       (list 'nnus-ui-info bg)))
               (p0 (cdr b)))
          (nnus-render-emit b fit-lbl (append (list 'face face) base-props))
          (push (list p0 (cdr b) 'nnus-html-action sym) buttons)
          (setq cur-w (+ cur-w (nnus-render-visual-width fit-lbl gstyle))))
        (setq first nil)))
    (nnus-render-emit
     b "]" (append (list 'face (list 'nnus-ui-muted bg)) base-props))
    (setq cur-w (1+ cur-w))
    (setq buttons (nnus-article-html--emit-switcher-rhs
                   b rhs-spec cur-w inner graphic-p gstyle
                   bg base-props buttons))
    (nnus-render-emit b "\n" (append '(face default) base-props))
    (list :text (nnus-render-build b)
          :buttons (nreverse buttons))))

(defun nnus-article-html-privacy-banner
    (html-meta block-remote-p width gstyle graphic-p)
  "Render soft-wrapped remote-image privacy banner for HTML-META.
BLOCK-REMOTE-P indicates whether remote images are currently blocked.
WIDTH, GSTYLE, and GRAPHIC-P control wrapping and surface styling.
Returns plist `(:text :buttons)' or nil when no banner is needed."
  (when html-meta
    (let* ((rem (or (plist-get html-meta :remote-images) 0))
           (trk (or (plist-get html-meta :tracking-pixels) 0))
           (doms (plist-get html-meta :remote-domains))
           (ascii-p (eq gstyle 'ascii))
           (sep (if ascii-p " | " " · "))
           (dom-s (when (and (sequencep doms) (> (length doms) 0))
                    (let* ((lst (append doms nil))
                           (head (seq-take lst 3))
                           (extra (- (length lst) (length head))))
                      (format " (%s%s)"
                              (mapconcat #'identity head ", ")
                              (if (> extra 0)
                                  (format " +%d" extra)
                                ""))))))
      (cond
       ((and block-remote-p (> (+ rem trk) 0))
        (let ((parts nil))
          (when (> rem 0)
            (push (format "blocked %d remote image%s%s"
                          rem (if (= rem 1) "" "s") (or dom-s ""))
                  parts))
          (when (> trk 0)
            (push (format "stripped %d tracking pixel%s"
                          trk (if (= trk 1) "" "s"))
                  parts))
          (nnus-article-format-banner
           'privacy
           (concat "Privacy: "
                   (mapconcat #'identity (nreverse parts) sep))
           width gstyle graphic-p
           (when (> rem 0)
             (list (list "[W D W: Load images]"
                         'nnus-html-action 'load-images))))))
       ((and (not block-remote-p) (> trk 0))
        (nnus-article-format-banner
         'info
         (format "Privacy: loaded remote images%sstripped %d tracking pixel%s"
                 sep trk (if (= trk 1) "" "s"))
         width gstyle graphic-p nil))
       (t nil)))))

;;;; Built-in `shr' Renderer (Zero Gnus Dependencies)

(defun nnus-article-html--refill-scaled-headings (inner)
  "Refill `shr-h1' heading lines in current buffer to fit INNER cols."
  (let* ((h1 (and (facep 'shr-h1)
                  (face-attribute 'shr-h1 :height nil t)))
         (scale (if (and (numberp h1) (> h1 1.0))
                    (max 1.05 (float h1))
                  1.3))
         (hcol (max 8 (floor (/ (float inner) (+ scale 0.08))))))
    (goto-char (point-min))
    (while (< (point) (point-max))
      (let* ((bol (line-beginning-position))
             (eol (line-end-position))
             (f (get-text-property bol 'face))
             (h1-p (or (eq f 'shr-h1)
                       (and (listp f) (memq 'shr-h1 f)))))
        (if (and h1-p (> (- eol bol) hcol))
            (let ((fill-column hcol))
              (fill-region bol eol nil t)
              (goto-char (line-end-position))
              (forward-line 1))
          (forward-line 1))))))

(defun nnus-article-html-render-shr
    (html width &optional allow-remote proportional-p)
  "Render sanitized HTML string with Emacs built-in `shr' inside WIDTH.
When ALLOW-REMOTE is nil, inhibits remote image loading.  When
PROPORTIONAL-P is nil, uses monospace alignment.  Returns a
propertized string prefixed with a 2-column left margin."
  (if (not (nnus-article-html-shr-available-p))
      ""
    (let* ((inner (max 8 (- (max 12 (or width 72)) 4)))
           (dom
            (with-temp-buffer
              (insert (or html ""))
              (libxml-parse-html-region (point-min) (point-max))))
           (rendered
            (with-temp-buffer
              (let ((shr-width inner)
                    (shr-inhibit-images (not allow-remote))
                    (shr-use-fonts proportional-p))
                (shr-insert-document dom))
              (nnus-article-html--refill-scaled-headings inner)
              (string-trim-right (buffer-string) "\n"))))
      (if (string-empty-p rendered)
          ""
        (concat
         (mapconcat (lambda (ln) (concat "  " ln))
                    (split-string rendered "\n")
                    "\n")
         "\n")))))

;;;; Embedded `xwidget-webkit' Lifecycle, Policy, Height, and Scrolling

(defun nnus-article-html--external-uri-p (uri)
  "Return non-nil when URI should be intercepted for `browse-url'."
  (and (stringp uri)
       (or (string-prefix-p "http://" uri)
           (string-prefix-p "https://" uri)
           (string-prefix-p "mailto:" uri))))

(defun nnus-article-html--extract-event-uri (event)
  "Extract navigation URI string from a `decide-policy' EVENT list."
  (let ((found nil))
    (dolist (el (if (listp event) event nil) found)
      (when (and (not found) (stringp el)
                 (string-match-p
                  "\\`\\(?:https?://\\|mailto:\\|file://\\|about:\\)"
                  el))
        (setq found el)))))

(defun nnus-article-html--update-footer (entry)
  "Update status footer span for mounted xwidget ENTRY if present."
  (let* ((buf (plist-get entry :buffer))
         (f-beg (plist-get entry :footer-beg))
         (f-end (plist-get entry :footer-end))
         (capped (plist-get entry :capped-p))
         (expanded (plist-get entry :expanded-p))
         (cur-h (or (plist-get entry :height) 200))
         (doc-h (or (plist-get entry :doc-height) cur-h))
         (scroll-y (or (plist-get entry :scroll-y) 0)))
    (when (and (buffer-live-p buf)
               (markerp f-beg) (markerp f-end)
               (eq (marker-buffer f-beg) buf)
               (< f-beg f-end))
      (with-current-buffer buf
        (let* ((inhibit-read-only t)
               (buffer-undo-list t)
               (pages (max 1 (ceiling (/ (float doc-h)
                                         (max 1.0 (float cur-h))))))
               (page (min pages
                          (1+ (floor (/ (float (+ scroll-y 8))
                                        (max 1.0 (float cur-h)))))))
               (status-raw
                (cond
                 (expanded "expanded · 0 inner scroll · [Collapse]")
                 (capped
                  (format "%d/%d · SPC scrolls · [Expand]"
                          page pages))
                 (t "fit-to-content · 0 inner scroll")))
               (win (get-buffer-window buf t))
               (max-w (if (window-live-p win)
                          (max 12 (- (window-body-width win) 4))
                        68))
               (status (nnus-render-fit-width status-raw max-w)))
          (save-excursion
            (delete-region f-beg f-end)
            (goto-char f-beg)
            (insert (propertize (concat "  " status)
                                'face 'nnus-ui-muted
                                'read-only t
                                'front-sticky t))
            (set-marker f-end (point))
            (when (or expanded capped)
              (let ((tag (if expanded "[Collapse]" "[Expand]")))
                (goto-char f-beg)
                (when (search-forward tag f-end t)
                  (make-text-button
                   (match-beginning 0) (match-end 0)
                   'face 'nnus-ui-info
                   'follow-link t
                   'action (lambda (_btn)
                             (nnus-article-html-toggle-expand
                              buf (plist-get entry :part-id)))
                   'help-echo "RET or click: toggle HTML height"))))))))))

(defun nnus-article-html--measure-and-fit (xw entry)
  "Query scrollHeight of XW and resize ENTRY to fit or cap cleanly."
  (when (and (fboundp 'xwidget-live-p)
             (xwidget-live-p xw)
             (fboundp 'xwidget-webkit-execute-script))
    (xwidget-webkit-execute-script
     xw
     (concat
      "(function(){var b=document.body,e=document.documentElement;"
      "return Math.max(b?b.scrollHeight:0,e?e.scrollHeight:0);})()")
     (lambda (val)
       (when (and (numberp val) (> val 0)
                  (xwidget-live-p xw))
         (let* ((doc-h (max 48 (ceiling (+ val 16))))
                (max-h (or (plist-get entry :max-height) 480))
                (exp-p (plist-get entry :expanded-p))
                (target-h (if exp-p doc-h (min doc-h max-h)))
                (w (or (plist-get entry :width) 640)))
           (plist-put entry :doc-height doc-h)
           (plist-put entry :height target-h)
           (plist-put entry :capped-p (and (not exp-p) (> doc-h max-h)))
           (xwidget-resize xw w target-h)
           (nnus-article-html--update-footer entry)))))))

(defun nnus-article-html--reload-entry (xw entry)
  "Reload cached sanitized local HTML payload for XW in ENTRY."
  (let* ((payload (plist-get entry :payload))
         (mode (and payload (plist-get payload :mode)))
         (file (and payload (plist-get payload :file)))
         (html (and payload (plist-get payload :html)))
         (css (nnus-article-html-build-css (plist-get entry :paper-p))))
    (cond
     ((and (equal mode "stage")
           (stringp file)
           (file-readable-p file)
           (fboundp 'xwidget-webkit-goto-uri))
      (xwidget-webkit-goto-uri xw (concat "file://" file)))
     ((and (stringp html) (fboundp 'xwidget-webkit-load-html))
      (xwidget-webkit-load-html
       xw (nnus-article-html-inject-css html css) "about:blank")))))

(defun nnus-article-html--inject-live-css (xw paper-p)
  "Inject current live Emacs theme CSS (honoring PAPER-P) into XW."
  (when (and xw (fboundp 'xwidget-live-p) (xwidget-live-p xw)
             (fboundp 'xwidget-webkit-execute-script))
    (let* ((css (nnus-article-html-build-css paper-p))
           (js (format
                (concat
                 "(function(c){var s=document.getElementById("
                 "'nnus-theme-css');"
                 "if(!s){s=document.createElement('style');"
                 "s.id='nnus-theme-css';"
                 "document.head.appendChild(s);}"
                 "s.textContent=c;})(%s);")
                (json-serialize css))))
      (xwidget-webkit-execute-script xw js))))

(defun nnus-article-html--xwidget-callback (xw xwidget-event-type)
  "Handle per-xwidget callback XWIDGET-EVENT-TYPE for embedded XW.
Dispatches `javascript-callback', injects theme CSS and measures
document height on `load-changed', intercepts external links on
`decide-policy' into `browse-url' without leaving the sanitized
document, and suppresses `download-callback'."
  (let* ((entry (and (fboundp 'xwidget-get)
                     (xwidget-get xw 'nnus-entry)))
         (ev last-input-event))
    (pcase xwidget-event-type
      ('javascript-callback
       (let ((proc (and (listp ev) (nth 3 ev)))
             (arg (and (listp ev) (nth 4 ev))))
         (when (functionp proc)
           (funcall proc arg))))
      ('load-changed
       (when (and entry
                  (or (not (listp ev))
                      (member "load-finished" ev)
                      (member 'load-finished ev)))
         (plist-put entry :loaded-p t)
         (when (equal (plist-get (plist-get entry :payload) :mode)
                      "stage")
           (nnus-article-html--inject-live-css
            xw (plist-get entry :paper-p)))
         (nnus-article-html--measure-and-fit xw entry)))
      ('decide-policy
       (let ((uri (nnus-article-html--extract-event-uri ev)))
         (when (and (nnus-article-html--external-uri-p uri)
                    (or (null entry) (plist-get entry :loaded-p)))
           (browse-url uri)
           (when (and entry (fboundp 'xwidget-live-p) (xwidget-live-p xw))
             (nnus-article-html--reload-entry xw entry)))))
      ('download-callback nil))))

(defun nnus-article-html-cleanup-buffer (&optional buffer)
  "Deterministically kill all embedded `xwidget' objects in BUFFER.
Reaps WebKitGTK child processes via `xwidget-delete-zombies' so no
background web process leaks across article switches or buffer kills."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (let ((live-fn (fboundp 'xwidget-live-p))
              (kill-fn (fboundp 'kill-xwidget))
              (seen nil))
          (dolist (entry nnus-article-html--xwidgets)
            (let ((xw (plist-get entry :xwidget))
                  (fb (plist-get entry :footer-beg))
                  (fe (plist-get entry :footer-end)))
              (when (markerp fb) (set-marker fb nil))
              (when (markerp fe) (set-marker fe nil))
              (when (and xw live-fn kill-fn (xwidget-live-p xw))
                (push xw seen)
                (when (fboundp 'xwidget-put)
                  (ignore-errors (xwidget-put xw 'callback nil))
                  (ignore-errors (xwidget-put xw 'nnus-entry nil)))
                (ignore-errors (kill-xwidget xw)))))
          (setq nnus-article-html--xwidgets nil)
          (when (and (fboundp 'get-buffer-xwidgets) live-fn kill-fn)
            (dolist (xw (get-buffer-xwidgets buf))
              (when (and (not (memq xw seen)) (xwidget-live-p xw))
                (push xw seen)
                (when (fboundp 'xwidget-put)
                  (ignore-errors (xwidget-put xw 'callback nil))
                  (ignore-errors (xwidget-put xw 'nnus-entry nil)))
                (ignore-errors (kill-xwidget xw)))))
          (when (and seen (fboundp 'xwidget-delete-zombies))
            (ignore-errors (xwidget-delete-zombies))))))))

(defun nnus-article-html-mount-xwidget
    (buffer pos width-px max-h-px payload opts)
  "Mount an embedded `xwidget-webkit' at POS in BUFFER.
WIDTH-PX and MAX-H-PX set initial pixel geometry; PAYLOAD is a plist
`(:mode \"blob\"|\"stage\" :html STR :file PATH)'.  OPTS carries
`:part-id', `:paper-p', `:footer-beg', and `:footer-end'.  Returns
the entry plist or nil when `xwidget-webkit' is unavailable."
  (when (and (buffer-live-p buffer)
             (nnus-article-html-webkit-available-p))
    (with-current-buffer buffer
      (let* ((inhibit-read-only t)
             (buffer-undo-list t)
             (init-w (max 200 (or width-px 640)))
             (init-h (max 120 (min 360 (or max-h-px 360))))
             (xw (save-excursion
                   (xwidget-insert pos 'webkit "nnus-html" init-w init-h)))
             (entry (list :xwidget xw
                          :buffer buffer
                          :part-id (plist-get opts :part-id)
                          :pos (copy-marker pos)
                          :payload payload
                          :width init-w
                          :height init-h
                          :max-height (max 140 (or max-h-px 480))
                          :doc-height init-h
                          :scroll-y 0
                          :capped-p nil
                          :expanded-p nil
                          :loaded-p nil
                          :paper-p (plist-get opts :paper-p)
                          :footer-beg (plist-get opts :footer-beg)
                          :footer-end (plist-get opts :footer-end))))
        (when (fboundp 'set-xwidget-query-on-exit-flag)
          (set-xwidget-query-on-exit-flag xw nil))
        (when (fboundp 'xwidget-put)
          (xwidget-put xw 'callback
                       #'nnus-article-html--xwidget-callback)
          (xwidget-put xw 'nnus-entry entry))
        (push entry nnus-article-html--xwidgets)
        (nnus-article-html--reload-entry xw entry)
        entry))))

(defun nnus-article-html-toggle-expand (buffer &optional part-id)
  "Toggle expanded height on mounted `xwidget' for PART-ID in BUFFER."
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (let ((entry (if part-id
                       (seq-find
                        (lambda (e) (eql (plist-get e :part-id) part-id))
                        nnus-article-html--xwidgets)
                     (car nnus-article-html--xwidgets))))
        (when entry
          (let* ((xw (plist-get entry :xwidget))
                 (next (not (plist-get entry :expanded-p)))
                 (doc-h (or (plist-get entry :doc-height) 300))
                 (max-h (or (plist-get entry :max-height) 480))
                 (h (if next doc-h (min doc-h max-h))))
            (plist-put entry :expanded-p next)
            (plist-put entry :capped-p (and (not next) (> doc-h max-h)))
            (plist-put entry :height h)
            (when (and xw (fboundp 'xwidget-live-p) (xwidget-live-p xw))
              (xwidget-resize xw (or (plist-get entry :width) 640) h))
            (nnus-article-html--update-footer entry)
            next))))))

(defun nnus-article-html-scroll-xwidget (buffer direction)
  "Scroll a capped visible `xwidget' in BUFFER in DIRECTION (`down'|`up').
Returns non-nil when the embedded `xwidget' consumed the page scroll,
or nil when the caller should scroll the Emacs buffer instead."
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (let ((consumed nil))
        (dolist (entry nnus-article-html--xwidgets)
          (when (and (not consumed)
                     (plist-get entry :capped-p)
                     (not (plist-get entry :expanded-p)))
            (let* ((xw (plist-get entry :xwidget))
                   (pos (plist-get entry :pos))
                   (cur-h (or (plist-get entry :height) 300))
                   (doc-h (or (plist-get entry :doc-height) cur-h))
                   (max-y (max 0 (- doc-h cur-h)))
                   (y (or (plist-get entry :scroll-y) 0))
                   (step (max 60 (floor (* cur-h 0.85))))
                   (visible (and (markerp pos)
                                 (pos-visible-in-window-p pos))))
              (when (and visible xw
                         (fboundp 'xwidget-live-p) (xwidget-live-p xw))
                (cond
                 ((and (eq direction 'down) (< y max-y))
                  (let ((ny (min max-y (+ y step))))
                    (plist-put entry :scroll-y ny)
                    (when (fboundp 'xwidget-webkit-execute-script)
                      (xwidget-webkit-execute-script
                       xw (format "window.scrollTo(0, %d);" ny)))
                    (nnus-article-html--update-footer entry)
                    (setq consumed t)))
                 ((and (eq direction 'up) (> y 0))
                  (let ((ny (max 0 (- y step))))
                    (plist-put entry :scroll-y ny)
                    (when (fboundp 'xwidget-webkit-execute-script)
                      (xwidget-webkit-execute-script
                       xw (format "window.scrollTo(0, %d);" ny)))
                    (nnus-article-html--update-footer entry)
                    (setq consumed t))))))))
        consumed))))

(defun nnus-article-html-resize-xwidgets (buffer width-px max-h-px)
  "Resize all mounted `xwidget' widgets in BUFFER to WIDTH-PX / MAX-H-PX."
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (dolist (entry nnus-article-html--xwidgets)
        (let ((xw (plist-get entry :xwidget)))
          (when (and xw (fboundp 'xwidget-live-p) (xwidget-live-p xw))
            (plist-put entry :width (max 200 width-px))
            (plist-put entry :max-height (max 140 max-h-px))
            (xwidget-resize xw (max 200 width-px)
                            (or (plist-get entry :height) 300))
            (nnus-article-html--measure-and-fit xw entry)))))))

(defun nnus-article-html-restyle-buffer (buffer paper-p)
  "Inject updated live theme CSS (honoring PAPER-P) into BUFFER xwidgets."
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (when nnus-article-html--xwidgets
        (dolist (entry nnus-article-html--xwidgets)
          (plist-put entry :paper-p paper-p)
          (let ((xw (plist-get entry :xwidget)))
            (if (plist-get entry :loaded-p)
                (nnus-article-html--inject-live-css xw paper-p)
              (nnus-article-html--reload-entry xw entry))))))))

(defun nnus-article-html-xwidget-count (&optional buffer)
  "Return count of currently tracked embedded `xwidget' objects in BUFFER."
  (let ((buf (or buffer (current-buffer))))
    (if (buffer-live-p buf)
        (length (buffer-local-value 'nnus-article-html--xwidgets buf))
      0)))

(provide 'nnus-article-html)
;;; nnus-article-html.el ends here
