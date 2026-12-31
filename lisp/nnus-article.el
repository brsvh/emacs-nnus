;;; nnus-article.el --- Block-widget Article view and delegation for nnus -*- lexical-binding: t; -*-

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

;; Major mode, keymap, MIME backend registration, paging, Message-ID
;; referral, and Summary key delegation for `*nnus-article*'.
;;
;; Buffer state and IPC fetching live in `nnus-article-view.el';
;; TextUI block widgets and frame assembly live in
;; `nnus-article-widgets.el'; article washing and display toggles live
;; in `nnus-article-wash.el'.

;;; Code:

(require 'button)
(require 'cl-lib)
(require 'nnus-article-format)
(require 'nnus-article-html)
(require 'nnus-article-view)
(require 'nnus-article-wash)
(require 'nnus-article-widgets)
(require 'nnus-mime)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)

(declare-function nnus-summary-next-page "nnus-summary"
                  (&optional lines circular stop))
(declare-function nnus-summary-prev-page "nnus-summary"
                  (&optional lines move))
(declare-function nnus-summary-expand-window "nnus-summary"
                  (&optional arg))
(declare-function nnus-summary-refer-article "nnus-summary"
                  (message-id))

(defvar nnus-article--own-keys
  '("SPC" "S-SPC" "DEL" "<delete>" "h" "s" "?" "<" ">"
    "TAB" "<backtab>" "RET" "<mouse-2>"
    "C-c ^" "C-c C-b" "C-c TAB" "C-h k" "C-h c" "C-h b")
  "Article buffer keys kept local and never delegated to Summary.")

;;;; MIME backend registration for `nnus-mime'

(defun nnus-article--mime-context (&optional part-num ensure-loaded)
  "Resolve article and optional MIME PART-NUM context for `nnus-mime'.
When ENSURE-LOADED is non-nil and the selected article is not yet
rendered in `*nnus-article*', fetch it synchronously first.  When
PART-NUM is `:none', omit part resolution."
  (let* ((ctx (nnus-article-wash-context))
         (sum (nth 0 ctx))
         (abuf (nth 1 ctx))
         (aid (nth 2 ctx))
         (same-p (nth 3 ctx))
         (fetched-p (nth 4 ctx))
         (view (nth 5 ctx))
         (gid (nth 6 ctx)))
    (when (and ensure-loaded (not same-p))
      (nnus-article-display
       sum aid
       :select nil
       :view view
       :group gid
       :fetched-p fetched-p
       :sync t))
    (with-current-buffer abuf
      (let* ((doc (nnus-article-doc))
             (parts (nnus-article-state-parts doc))
             (part nil))
        (unless (eq part-num :none)
          (let ((pid (cond
                      ((integerp part-num) part-num)
                      ((get-text-property (point) 'nnus-part-id))
                      (parts (plist-get (car parts) :id))
                      (t nil))))
            (setq part
                  (and pid
                       (seq-find
                        (lambda (p) (eql (plist-get p :id) pid))
                        parts)))
            (unless part
              (user-error "No such MIME part: %s" (or pid "none")))))
        (list :summary sum
              :article abuf
              :aid aid
              :view view
              :group gid
              :wash (nnus-article-state-wash doc)
              :prefer (nnus-article-state-prefer doc)
              :parts parts
              :part part)))))

(defun nnus-article--mime-inlined-p (abuf pid)
  "Return non-nil when MIME part PID is currently inlined in ABUF."
  (with-current-buffer abuf
    (assq pid (nnus-article-state-inlined-parts (nnus-article-doc)))))

(defun nnus-article--mime-set-inlined (abuf pid entry)
  "Update inlined MIME part PID in ABUF to ENTRY (or remove if nil)."
  (with-current-buffer abuf
    (let* ((doc (nnus-article-doc))
           (rest (assq-delete-all
                  pid (nnus-article-state-inlined-parts doc))))
      (setf (nnus-article-state-inlined-parts doc)
            (if entry (cons (cons pid entry) rest) rest))))
  (nnus-article-refresh abuf t))

(defun nnus-article--mime-toggle-collapsed (abuf part)
  "Toggle `:collapsed' state of MIME PART in ABUF and refresh."
  (let ((next (not (plist-get part :collapsed))))
    (with-current-buffer abuf
      (plist-put part :collapsed next))
    (nnus-article-refresh abuf t)
    next))

(setq nnus-mime-article-backend
      (list :context #'nnus-article--mime-context
            :inlined-p #'nnus-article--mime-inlined-p
            :set-inlined #'nnus-article--mime-set-inlined
            :toggle-collapsed #'nnus-article--mime-toggle-collapsed))

;;;; Article-buffer paging, wrapping, focus, and help commands

(defun nnus-article-goto-next-page (&optional lines)
  "Scroll forward one page (or LINES lines) in `*nnus-article*'.
Scrolls any capped visible embedded `xwidget' before paging the
buffer.  At the end of the article, delegate to
`nnus-summary-next-page' so `SPC' advances to the next unread
article."
  (interactive "P")
  (unless (and (null lines)
               (nnus-article-html-scroll-xwidget (current-buffer) 'down))
    (let ((sum (nnus-article-summary)))
      (if (pos-visible-in-window-p (point-max))
          (if (buffer-live-p sum)
              (let ((swin (get-buffer-window sum t)))
                (if (window-live-p swin)
                    (with-selected-window swin
                      (with-current-buffer sum
                        (nnus-summary-next-page lines)))
                  (with-current-buffer sum
                    (nnus-summary-next-page lines))))
            (message "End of article"))
        (if lines
            (scroll-up (prefix-numeric-value lines))
          (scroll-up-command))))))

(defun nnus-article-goto-prev-page (&optional lines)
  "Scroll backward one page (or LINES lines) in `*nnus-article*'.
Scrolls any capped visible embedded `xwidget' upward before paging
the Emacs buffer."
  (interactive "P")
  (unless (and (null lines)
               (nnus-article-html-scroll-xwidget (current-buffer) 'up))
    (if (pos-visible-in-window-p (point-min))
        (message "Beginning of article")
      (if lines
          (scroll-down (prefix-numeric-value lines))
        (scroll-down-command)))))

(defun nnus-article-toggle-wrap-code ()
  "Toggle line wrapping for the verbatim code or diff block at point."
  (interactive)
  (let ((pid (get-text-property (point) 'nnus-part-id)))
    (unless pid
      (user-error "No article block at point"))
    (let ((part (seq-find (lambda (p) (eql (plist-get p :id) pid))
                          (nnus-article-state-parts (nnus-article-doc)))))
      (unless (and part (member (plist-get part :kind)
                                '("diff" "code" "raw")))
        (user-error "Current block is not a diff or code block"))
      (plist-put part :code-wrapped
                 (not (plist-get part :code-wrapped)))
      (nnus-article-refresh (current-buffer) t))))

(defun nnus-article--wrapped-message-id-at-point ()
  "Extract a `<id@host>' reference hard-wrapped across adjacent lines."
  (save-excursion
    (let* ((pt (point))
           (lim-beg (save-excursion (forward-line -2)
                                    (line-beginning-position)))
           (lim-end (save-excursion (forward-line 2)
                                    (line-end-position)))
           (open-pos (save-excursion
                       (when (search-backward "<" lim-beg t)
                         (point))))
           (close-pos (and open-pos
                           (save-excursion
                             (goto-char open-pos)
                             (when (search-forward ">" lim-end t)
                               (point))))))
      (when (and open-pos close-pos
                 (<= open-pos pt) (<= pt close-pos))
        (let* ((raw (buffer-substring-no-properties open-pos close-pos))
               (inner (substring raw 1 (1- (length raw))))
               (joined (concat
                        "<"
                        (replace-regexp-in-string
                         "\r?\n[ \t]*\\(?:[│|][ \t]*\\)*" "" inner)
                        ">")))
          (when (string-match-p
                 "\\`<[^ \t\n\r<>@]+@[^ \t\n\r<>@]+>\\'" joined)
            joined))))))

(defun nnus-article--message-id-at-point ()
  "Extract a `<id@host>' or `news:id@host' reference on the current line."
  (or (when-let* ((btn (button-at (point)))
                  (mid (button-get btn 'nnus-mid)))
        (and (stringp mid) (not (string-empty-p mid)) mid))
      (let* ((bol (line-beginning-position))
             (eol (line-end-position))
             (pt (point))
             (rx (concat
                  "\\(?:<\\([^ \t\n\r<>@]+@[^ \t\n\r<>@]+\\)>\\|"
                  "\\b[Nn][Ee][Ww][Ss]:"
                  "\\([^ \t\n\r<>@]+@[^ \t\n\r<>@]+\\)\\)"))
             (best nil)
             (best-dist most-positive-fixnum))
        (save-excursion
          (goto-char bol)
          (while (re-search-forward rx eol t)
            (let* ((mbeg (match-beginning 0))
                   (mend (match-end 0))
                   (m1 (match-string-no-properties 1))
                   (m2 (match-string-no-properties 2))
                   (id (or m1
                           (and m2
                                (string-trim-right m2 "[.,;:!?)\"']+"))))
                   (dist (cond
                          ((and (<= mbeg pt) (<= pt mend)) 0)
                          ((>= mbeg pt) (- mbeg pt))
                          (t (+ 100000 (- pt mend))))))
              (when (and id (< dist best-dist))
                (setq best (concat "<" id ">")
                      best-dist dist)))))
        (or best (nnus-article--wrapped-message-id-at-point)))))

(defun nnus-article--refer-mid (mid)
  "Refer to Message-ID MID via the paired Summary buffer."
  (let ((sum (nnus-article-summary-buffer)))
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (with-current-buffer sum
      (nnus-summary-refer-article mid))))

(setq nnus-article-refer-handler #'nnus-article--refer-mid)

;;;###autoload
(defun nnus-article-refer-article ()
  "Fetch the article whose Message-ID appears around point (`C-c ^')."
  (interactive)
  (let ((mid (nnus-article--message-id-at-point)))
    (unless mid
      (user-error "No references around point"))
    (nnus-article--refer-mid mid)))

(defun nnus-article-show-summary ()
  "Select the paired `*nnus-summary*' window from `*nnus-article*'."
  (interactive)
  (let ((sum (nnus-article-summary-buffer)))
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (let ((win (or (get-buffer-window sum t)
                   (nnus-window-display-in-role sum nil))))
      (select-window win))))

(defun nnus-article-describe-briefly ()
  "Display a brief overview of `*nnus-article*' commands."
  (interactive)
  (message "%s"
           (concat
            "SPC/DEL page, </> top/bottom, TAB/S-TAB buttons, "
            "RET open, u copy URL, h/s summary, other keys -> Summary")))

;;;; Article -> Summary key delegation (Emacs 29+ keymap API)

(defun nnus-article-read-summary-keys (&optional _arg)
  "Read a Summary key sequence and run it in `*nnus-summary*'.
Pushes `last-command-event' back to the front of
`unread-command-events', reads the complete key sequence vector with
the Summary buffer active, preserves `current-prefix-arg', executes
the command in the Summary window, and returns focus to the Article
window when it remains live."
  (interactive "P")
  (let ((sum (nnus-article-summary))
        (art-buf (current-buffer))
        (art-win (selected-window))
        keys func)
    (unless (buffer-live-p sum)
      (user-error "No summary buffer"))
    (with-current-buffer sum
      (push last-command-event unread-command-events)
      (setq keys (read-key-sequence-vector nil t)
            func (keymap-lookup nil (key-description keys) t)))
    (if (or (null func) (eq func 'undefined) (numberp func))
        (user-error "%s is undefined" (key-description keys))
      (let ((swin (get-buffer-window sum t)))
        (if (window-live-p swin)
            (progn
              (select-window swin)
              (with-current-buffer sum
                (call-interactively func)))
          (with-current-buffer sum
            (call-interactively func))))
      (when (and (not (eq func #'nnus-summary-expand-window))
                 (window-live-p art-win)
                 (buffer-live-p art-buf)
                 (eq (window-buffer art-win) art-buf))
        (select-window art-win)))))

(defun nnus-article--resolve-key-help (keys)
  "Return `(SCOPE DESC . CMD)' for key vector KEYS in Article.
SCOPE is `article', `summary', or `global'.  When KEYS hits a
delegated Summary prefix, continue reading inside `*nnus-summary*'."
  (let* ((desc (key-description keys))
         (local-cmd (keymap-lookup (current-local-map) desc t))
         (global-cmd (keymap-lookup nil desc t))
         (sum (nnus-article-summary)))
    (cond
     ((eq local-cmd #'nnus-article-read-summary-keys)
      (if (buffer-live-p sum)
          (with-current-buffer sum
            (let ((scmd (keymap-lookup nil desc t)))
              (if (keymapp scmd)
                  (progn
                    (setq unread-command-events
                          (append (listify-key-sequence keys)
                                  unread-command-events))
                    (let* ((full (read-key-sequence-vector nil t))
                           (fdesc (key-description full))
                           (fcmd (keymap-lookup nil fdesc t)))
                      (list 'summary fdesc fcmd)))
                (list 'summary desc scmd))))
        (list 'article desc local-cmd)))
     (local-cmd (list 'article desc local-cmd))
     (t (list 'global desc global-cmd)))))

(defun nnus-article-describe-key-briefly (&optional insert)
  "Describe the command bound to a key sequence in `*nnus-article*'.
Resolves delegated Summary keys to their actual Summary command.
With prefix argument INSERT, insert the message into the buffer."
  (interactive "P")
  (let* ((keys (read-key-sequence-vector "Describe key briefly: " t))
         (info (nnus-article--resolve-key-help keys))
         (scope (nth 0 info))
         (desc (nth 1 info))
         (cmd (nth 2 info))
         (text
          (cond
           ((or (null cmd) (eq cmd 'undefined))
            (format "%s is undefined" desc))
           ((eq scope 'summary)
            (format "%s delegates to Summary command `%s'" desc cmd))
           (t (format "%s runs the command `%s'" desc cmd)))))
    (if insert
        (insert text)
      (message "%s" text))))

(defun nnus-article-describe-key ()
  "Display full documentation for a key sequence in `*nnus-article*'.
Resolves delegated keys to the underlying `*nnus-summary*' command."
  (interactive)
  (let* ((keys (read-key-sequence-vector "Describe key: " t))
         (info (nnus-article--resolve-key-help keys))
         (desc (nth 1 info))
         (cmd (nth 2 info)))
    (if (and (symbolp cmd) (fboundp cmd) (not (eq cmd 'undefined)))
        (describe-function cmd)
      (message "%s is undefined" desc))))

(defun nnus-article-describe-bindings (&optional prefix)
  "Show all keybindings active in `*nnus-article*' for PREFIX."
  (interactive "P")
  (describe-bindings (and prefix (read-key-sequence-vector
                                  "Describe bindings for prefix: "))))

;;;; Keymap and major mode

(defvar-keymap nnus-article-mode-map
  :doc "Keymap for `nnus-article-mode' with Summary key delegation."
  :parent textui-mode-map
  ;; Article own keys (never delegated).
  "SPC" #'nnus-article-goto-next-page
  "S-SPC" #'nnus-article-goto-prev-page
  "DEL" #'nnus-article-goto-prev-page
  "<delete>" #'nnus-article-goto-prev-page
  "<" #'beginning-of-buffer
  ">" #'end-of-buffer
  "h" #'nnus-article-show-summary
  "s" #'nnus-article-show-summary
  "?" #'nnus-article-describe-briefly
  "C-h k" #'nnus-article-describe-key
  "C-h c" #'nnus-article-describe-key-briefly
  "C-h b" #'nnus-article-describe-bindings
  "C-c ^" #'nnus-article-refer-article
  "C-c C-b" #'nnus-bug
  "C-c TAB" #'nnus-info-find-node
  ;; Digits and negative argument stay local for prefix counts.
  "0" #'digit-argument
  "1" #'digit-argument
  "2" #'digit-argument
  "3" #'digit-argument
  "4" #'digit-argument
  "5" #'digit-argument
  "6" #'digit-argument
  "7" #'digit-argument
  "8" #'digit-argument
  "9" #'digit-argument
  "-" #'negative-argument
  ;; Native button navigation.
  "TAB" #'forward-button
  "<backtab>" #'backward-button
  "RET" #'push-button
  "<mouse-2>" #'push-button
  ;; Explicit Gnus-aligned delegated Summary keys.
  "C-d" #'nnus-article-read-summary-keys
  "e" #'nnus-article-read-summary-keys
  "M-g" #'nnus-article-read-summary-keys
  "M-^" #'nnus-article-read-summary-keys
  "M-#" #'nnus-article-read-summary-keys
  "M-*" #'nnus-article-read-summary-keys
  "M-u" #'nnus-article-read-summary-keys
  "<remap> <self-insert-command>" #'nnus-article-read-summary-keys)

(defun nnus-article-install-delegation (&optional summary-map)
  "Install Summary first-event delegation into `nnus-article-mode-map'.
Scans SUMMARY-MAP (defaulting to `nnus-summary-mode-map' when bound)
via `map-keymap-internal' (parents excluded), skipping Article own
keys, digits, `-', `remap', mouse/touch events, and `C-c'/`C-x'/`C-h'.
Expands `ESC' into individual Meta keys so global `M-x' and `M-:'
remain reachable while overriding inherited `special-mode-map' keys."
  (let ((smap (or summary-map
                  (and (boundp 'nnus-summary-mode-map)
                       nnus-summary-mode-map))))
    (when (and (keymapp smap) (boundp 'nnus-article-mode-map))
      (let ((own (mapcar (lambda (k) (aref (key-parse k) 0))
                         nnus-article--own-keys))
            (skip (list ?\C-c ?\C-x ?\C-h 'remap 'follow-link)))
        (map-keymap-internal
         (lambda (ev def)
           (cond
            ((or (memq ev own)
                 (memq ev skip)
                 (consp ev)
                 (and (integerp ev) (<= ?0 ev ?9))
                 (eq ev ?-)
                 (and (symbolp ev)
                      (string-match-p
                       "mouse\\|touch\\|wheel" (symbol-name ev)))))
            ((and (eq ev ?\e) (keymapp def))
             (map-keymap-internal
              (lambda (sub _d)
                (when (integerp sub)
                  (let ((mkey (key-description
                               (vector (logior sub (ash 1 27))))))
                    (when (and (key-valid-p mkey)
                               (not (member mkey
                                            nnus-article--own-keys)))
                      (keymap-set nnus-article-mode-map mkey
                                  #'nnus-article-read-summary-keys)))))
              def))
            (t
             (let ((kdesc (key-description (vector ev))))
               (when (and (key-valid-p kdesc)
                          (not (member kdesc nnus-article--own-keys)))
                 (keymap-set nnus-article-mode-map kdesc
                             #'nnus-article-read-summary-keys))))))
         smap)
        (keymap-set nnus-article-mode-map
                    "<remap> <self-insert-command>"
                    #'nnus-article-read-summary-keys)))))

(nnus-article-install-delegation)

;;;###autoload
(define-derived-mode nnus-article-mode textui-mode "nnus-Art"
  "Major mode for reading articles in `*nnus-article*'."
  (nnus-article-view-setup-mode))

(setq nnus-article-mode-handler #'nnus-article-mode)

(provide 'nnus-article)
;;; nnus-article.el ends here
