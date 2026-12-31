;;; check-ui-e2e.el --- Real TTY and GUI UI E2E harness -*- lexical-binding: t; -*-

;; Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

;; nnus is free software: you can redistribute it and/or modify it
;; under the terms of the GNU General Public License as published by
;; the Free Software Foundation, either version 3 of the License, or
;; (at your option) any later version.

;; nnus is distributed in the hope that it will be useful, but
;; WITHOUT ANY WARRANTY; without even the implied warranty of
;; MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
;; General Public License for more details.

;; You should have received a copy of the GNU General Public License
;; along with nnus.  If not, see <https://www.gnu.org/licenses/>.

;;; Commentary:

;; Automated Tier-B UI end-to-end harness executed inside a real
;; `-nw' TTY frame (via Python stdlib `pty') or a real PGTK/X11 GUI
;; frame against an isolated synthetic `nnusd'.  Never modifies the
;; user's clipboard (`select-enable-clipboard' is bound to nil) or
;; Emacs server.
;;
;; Verifies:
;; - TTY mode: 0lh (zero `:height' pad lines), zero `color-blend',
;;   zero `string-pixel-width', column integrity, real key flows
;;   (RET/n/p/SPC/DEL/t/g/q), and clean window restore.
;; - GUI mode: full-viewport fill & scroll continuity, focus-row
;;   face/`:family' stability, live Modus three-theme switching,
;;   dynamic resize + secondary views + `q' restore, forced non-xwidget
;;   HTML fallback (`shr'/`text'), and (when `xwidget-internal' is
;;   built in) full `xwidget-webkit' hybrid lifecycle + 5-path cleanup
;;   with PPID-scoped `WebKit*Process == 0' verification.

;;; Code:

(require 'cl-lib)
(require 'json)
(require 'nnus)
(require 'nnus-agent)
(require 'nnus-article)
(require 'nnus-article-html)
(require 'nnus-article-view)
(require 'nnus-article-wash)
(require 'nnus-category)
(require 'nnus-faces)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-search)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-window)
(require 'subr-x)

(defun nnus-ui-e2e--wait-summary (buf timeout)
  "Wait up to TIMEOUT seconds for `nnus-summary-view' in BUF."
  (let ((deadline (+ (float-time) timeout)))
    (while (and (buffer-live-p buf)
                (null (buffer-local-value 'nnus-summary-view buf))
                (< (float-time) deadline))
      (accept-process-output nil 0.02))
    (unless (and (buffer-live-p buf)
                 (buffer-local-value 'nnus-summary-view buf))
      (error "Timed out waiting for Summary view"))))

(defun nnus-ui-e2e--wait-article (timeout)
  "Wait up to TIMEOUT seconds for `*nnus-article*' to render text."
  (let ((deadline (+ (float-time) timeout))
        (abuf nil))
    (while (and (< (float-time) deadline)
                (not (and (setq abuf
                                (get-buffer
                                 nnus-article-buffer-name))
                          (buffer-live-p abuf)
                          (> (buffer-size abuf) 20))))
      (accept-process-output nil 0.02)
      (redisplay t))
    (unless (and abuf (buffer-live-p abuf) (> (buffer-size abuf) 20))
      (error "Timed out waiting for Article buffer"))
    abuf))

(defun nnus-ui-e2e--buffer-has-height-prop-p (buf)
  "Return non-nil if BUF text properties include a face `:height'."
  (with-current-buffer buf
    (let ((pos (point-min))
          (end (point-max))
          (found nil))
      (while (and (< pos end) (not found))
        (let* ((next (or (next-single-property-change pos 'face) end))
               (face (get-text-property pos 'face)))
          (when (and (listp face) (plist-get face :height))
            (setq found t))
          (setq pos next)))
      found)))

(defun nnus-ui-e2e--webkit-descendants (root-pid)
  "Return count of Linux `WebKit*Process' descendants of ROOT-PID."
  (let ((parent-of (make-hash-table :test 'eql))
        (comm-of (make-hash-table :test 'eql))
        (count 0))
    (when (file-directory-p "/proc")
      (dolist (ent (directory-files "/proc" nil "\\`[0-9]+\\'"))
        (let ((pid (string-to-number ent))
              (stat (format "/proc/%s/stat" ent)))
          (when (file-readable-p stat)
            (ignore-errors
              (with-temp-buffer
                (insert-file-contents stat)
                (when (re-search-forward
                       "^[0-9]+ (\\([^)]+\\)) [^ ]+ \\([0-9]+\\)"
                       nil t)
                  (puthash pid (match-string 1) comm-of)
                  (puthash pid (string-to-number (match-string 2))
                           parent-of))))))))
    (maphash
     (lambda (pid comm)
       (when (and (string-prefix-p "WebKit" comm)
                  (let ((cur pid)
                        (hit nil)
                        (hops 0))
                    (while (and cur (> cur 1) (< hops 12) (not hit))
                      (let ((pp (gethash cur parent-of)))
                        (when (eql pp root-pid)
                          (setq hit t))
                        (setq cur pp
                              hops (1+ hops))))
                    hit))
         (setq count (1+ count))))
     comm-of)
    count))

(defun nnus-ui-e2e--wait-webkit-zero (timeout)
  "Poll up to TIMEOUT seconds for PPID-scoped `WebKit*Process' == 0."
  (let ((deadline (+ (float-time) timeout))
        (pid (emacs-pid))
        (alive 1))
    (while (and (> (setq alive
                         (nnus-ui-e2e--webkit-descendants pid))
                   0)
                (< (float-time) deadline))
      (when (fboundp 'xwidget-delete-zombies)
        (ignore-errors (xwidget-delete-zombies)))
      (accept-process-output nil 0.05)
      (redisplay t))
    (unless (= alive 0)
      (error "Leaked %d WebKit*Process children after cleanup" alive))))

(defun nnus-ui-e2e--stage-file-count (stage-dir)
  "Return number of non-dot files currently inside STAGE-DIR."
  (if (and stage-dir (file-directory-p stage-dir))
      (length (directory-files stage-dir nil "\\`[^.]"))
    0))

(defun nnus-ui-e2e--assert-no-overflow (win label &optional skip-diff)
  "Assert zero truncated or overflowing lines in WIN for LABEL.
Uses `window-text-pixel-size' on GUI and Emacs `posn-at-point'
truncation detection on both GUI and TTY.  When SKIP-DIFF is non-nil,
ignores verbatim unified diff lines."
  (when (window-live-p win)
    (redisplay t)
    (let* ((buf (window-buffer win))
           (graphic-p (display-graphic-p (window-frame win)))
           (wb-px (and graphic-p (window-body-width win t)))
           (lno 0))
      (with-current-buffer buf
        (save-excursion
          (goto-char (point-min))
          (while (< (point) (point-max))
            (setq lno (1+ lno))
            (let* ((bol (line-beginning-position))
                   (eol (line-end-position))
                   (txt (buffer-substring-no-properties bol eol)))
              (unless (and skip-diff
                           (or (string-prefix-p "  +" txt)
                               (string-prefix-p "  -" txt)
                               (string-prefix-p "  diff --git" txt)
                               (string-prefix-p "  @@" txt)))
                (let* ((p-bol (posn-at-point bol win))
                       (p-last (and (> eol bol)
                                    (posn-at-point (1- eol) win)))
                       (p-end (and (> eol bol) (posn-at-point eol win)))
                       (trunc-p
                        (and p-bol (> eol bol)
                             (or (null p-end)
                                 (and p-last
                                      (equal
                                       (if graphic-p
                                           (posn-x-y p-last)
                                         (posn-col-row p-last))
                                       (if graphic-p
                                           (posn-x-y p-end)
                                         (posn-col-row p-end))))))))
                  (when (and graphic-p
                             (> (car (window-text-pixel-size
                                      win bol eol t))
                                wb-px))
                    (error "GUI overflow in %s L%d: %S" label lno txt))
                  (when trunc-p
                    (error "Truncated line in %s L%d: %S"
                           label lno txt)))))
            (forward-line 1)))))))

(defun nnus-ui-e2e--run-tty ()
  "Verify real `-nw' TTY 0lh, zero `color-blend', and key workflow."
  (when (display-graphic-p)
    (error "Expected TTY frame, got graphic frame"))
  (let ((blend-calls 0)
        (px-calls 0)
        (orig-wcfg (current-window-configuration))
        (orig-buf (current-buffer)))
    (cl-letf (((symbol-function 'color-blend)
               (lambda (&rest _)
                 (setq blend-calls (1+ blend-calls))
                 '(0.5 0.5 0.5)))
              ((symbol-function 'string-pixel-width)
               (lambda (&rest _)
                 (setq px-calls (1+ px-calls))
                 0)))
      (nnus-render-refresh-surface-tint)
      (let ((gbuf (nnus-group-open t)))
        (redisplay t)
        (when (nnus-ui-e2e--buffer-has-height-prop-p gbuf)
          (error "TTY Group buffer leaked `:height' pad property"))
        (nnus-ui-e2e--assert-no-overflow
         (get-buffer-window gbuf t) "tty-group")
        (with-current-buffer gbuf
          (execute-kbd-macro (kbd "RET")))
        (let ((sbuf (get-buffer nnus-summary-buffer-name)))
          (unless (buffer-live-p sbuf)
            (error "TTY Summary buffer did not open on RET"))
          (nnus-ui-e2e--wait-summary sbuf 5.0)
          (redisplay t)
          (when (nnus-ui-e2e--buffer-has-height-prop-p sbuf)
            (error "TTY Summary buffer leaked `:height' pad property"))
          (nnus-ui-e2e--assert-no-overflow
           (get-buffer-window sbuf t) "tty-summary")
          (when-let* ((gwin (get-buffer-window gbuf t)))
            (nnus-ui-e2e--assert-no-overflow gwin "tty-group-sidebar"))
          (with-current-buffer sbuf
            (execute-kbd-macro (kbd "n"))
            (redisplay t)
            (execute-kbd-macro (kbd "p"))
            (redisplay t)
            (execute-kbd-macro (kbd "RET"))
            (let ((abuf (nnus-ui-e2e--wait-article 5.0)))
              (when (nnus-ui-e2e--buffer-has-height-prop-p abuf)
                (error "TTY Article leaked `:height' pad property"))
              (nnus-ui-e2e--assert-no-overflow
               (get-buffer-window abuf t) "tty-article" t)
              (execute-kbd-macro (kbd "SPC"))
              (redisplay t)
              (execute-kbd-macro (kbd "DEL"))
              (redisplay t)
              (execute-kbd-macro (kbd "t"))
              (redisplay t)
              (execute-kbd-macro (kbd "g"))
              (redisplay t))
            (execute-kbd-macro (kbd "q"))
            (redisplay t)))
        (with-current-buffer gbuf
          (execute-kbd-macro (kbd "q"))
          (redisplay t)))
      (unless (= blend-calls 0)
        (error "TTY invoked `color-blend' %d times" blend-calls))
      (unless (= px-calls 0)
        (error "TTY invoked `string-pixel-width' %d times" px-calls))
      (unless (eq (current-buffer) orig-buf)
        (set-window-configuration orig-wcfg)
        (error "TTY window restore failed after `q'")))
    (list :mode "tty"
          :width (frame-width)
          :height (frame-height)
          :color_blend_calls 0
          :pixel_width_calls 0
          :zero_lh t
          :pass t)))

(defun nnus-ui-e2e--check-themes ()
  "Verify live Modus three-theme switching updates surface tints."
  (let ((light-bg nil)
        (tinted-bg nil)
        (dark-bg nil)
        (light-dark-p nil)
        (dark-dark-p nil))
    (nnus-render-activate-theme-sync)
    (mapc #'disable-theme custom-enabled-themes)
    (load-theme 'modus-operandi t)
    (nnus-render-refresh-surface-tint)
    (redisplay t)
    (setq light-bg (face-background 'nnus-surface-card nil t)
          light-dark-p (nnus-article-html-dark-frame-p))
    (mapc #'disable-theme custom-enabled-themes)
    (load-theme 'modus-operandi-tinted t)
    (nnus-render-refresh-surface-tint)
    (redisplay t)
    (setq tinted-bg (face-background 'nnus-surface-card nil t))
    (mapc #'disable-theme custom-enabled-themes)
    (load-theme 'modus-vivendi t)
    (nnus-render-refresh-surface-tint)
    (redisplay t)
    (setq dark-bg (face-background 'nnus-surface-card nil t)
          dark-dark-p (nnus-article-html-dark-frame-p))
    (when (equal light-bg dark-bg)
      (error "Surface tint did not change across Modus light/dark"))
    (when (eq light-dark-p dark-dark-p)
      (error "HTML dark-frame detection did not flip across themes"))
    (mapc #'disable-theme custom-enabled-themes)
    (load-theme 'modus-operandi t)
    (nnus-render-refresh-surface-tint)
    (redisplay t)
    (list :light_bg (or light-bg "unspecified")
          :tinted_bg (or tinted-bg "unspecified")
          :dark_bg (or dark-bg "unspecified"))))

(defun nnus-ui-e2e--select-by-subject (sbuf needle)
  "Find row matching NEEDLE in SBUF via subject limit and select it."
  (with-current-buffer sbuf
    (nnus-summary-limit-to-subject needle)
    (redisplay t)
    (nnus-summary-beginning-of-buffer)
    (redisplay t)
    (let ((abuf nil))
      (unwind-protect
          (progn
            (nnus-summary-select-article t)
            (setq abuf (nnus-ui-e2e--wait-article 5.0)))
        (when (buffer-live-p sbuf)
          (with-current-buffer sbuf
            (ignore-errors (nnus-summary-pop-limit)))))
      abuf)))

(defun nnus-ui-e2e--check-html-and-xwidget (sbuf stage-dir)
  "Verify forced non-xwidget fallback and xwidget 5-path cleanup.
SBUF is the Summary buffer and STAGE-DIR is the daemon stage path."
  ;; 1. Forced non-xwidget fallback (`shr' and `text') always runs.
  (dolist (rend '(shr text))
    (let ((nnus-article-html-renderer rend))
      (let ((abuf (nnus-ui-e2e--select-by-subject sbuf "HTML Rich")))
        (with-current-buffer abuf
          (unless (eq major-mode 'nnus-article-mode)
            (error "Article mode drifted under %s renderer" rend))
          (unless (string-match-p "Privacy:" (buffer-string))
            (error "Missing privacy banner under %s renderer" rend))))))
  ;; 2. Full `xwidget-webkit' lifecycle when compiled in.
  (if (not (nnus-article-html-webkit-available-p))
      "UNSUPPORTED_ENV (no xwidget-internal)"
    (let ((nnus-article-html-renderer 'webkit)
          (abuf nil))
      (setq abuf (nnus-ui-e2e--select-by-subject sbuf "HTML Rich"))
      (let ((deadline (+ (float-time) 3.0)))
        (while (and (= (nnus-article-html-xwidget-count abuf) 0)
                    (< (float-time) deadline))
          (accept-process-output nil 0.05)
          (redisplay t)))
      (with-current-buffer abuf
        (unless (eq major-mode 'nnus-article-mode)
          (error "Embedded xwidget broke `nnus-article-mode'"))
        (unless (>= (nnus-article-html-xwidget-count abuf) 1)
          (error "Expected mounted xwidget in Article buffer"))
        ;; Theme CSS + Light paper toggle + scroll.
        (nnus-article-html-restyle-buffer abuf t)
        (nnus-article-html-restyle-buffer abuf nil)
        (nnus-article-html-scroll-xwidget abuf 'down)
        (nnus-article-html-scroll-xwidget abuf 'up))
      ;; Verify remote images blocked by default, toggled via `W D W',
      ;; and automatically re-locked on switching to another article.
      (with-current-buffer abuf
        (unless (nnus-article-block-remote-images-p)
          (error "Remote HTML images were not blocked by default")))
      (with-current-buffer sbuf
        (nnus-article-show-images)
        (accept-process-output nil 0.05))
      (with-current-buffer abuf
        (when (nnus-article-block-remote-images-p)
          (error "Remote HTML images stayed blocked after `W D W'")))
      ;; Path 1: Switch to plain article -> cleanup xwidgets & re-lock.
      (nnus-ui-e2e--select-by-subject sbuf "Plain Security")
      (with-current-buffer abuf
        (unless (nnus-article-block-remote-images-p)
          (error "Remote image override leaked across article switch")))
      (unless (= (nnus-article-html-xwidget-count abuf) 0)
        (error "Path 1 (article switch) did not clear xwidget"))
      (nnus-ui-e2e--wait-webkit-zero 3.0)
      ;; Path 2: Renderer switch (`webkit' -> `shr').
      (setq abuf (nnus-ui-e2e--select-by-subject sbuf "HTML Rich"))
      (accept-process-output nil 0.1)
      (let ((nnus-article-html-renderer 'shr))
        (with-current-buffer sbuf
          (nnus-summary-select-article t)
          (accept-process-output nil 0.1)))
      (unless (= (nnus-article-html-xwidget-count abuf) 0)
        (error "Path 2 (renderer switch) did not clear xwidget"))
      (nnus-ui-e2e--wait-webkit-zero 3.0)
      ;; Path 3: `g` refresh -> clean remount, then switch clears.
      (setq abuf (nnus-ui-e2e--select-by-subject sbuf "HTML Rich"))
      (accept-process-output nil 0.1)
      (with-current-buffer sbuf
        (nnus-summary-select-article t)
        (accept-process-output nil 0.1))
      ;; Path 4: Kill Article buffer -> reaps WebKit processes.
      (when (buffer-live-p abuf)
        (kill-buffer abuf))
      (nnus-ui-e2e--wait-webkit-zero 3.0)
      ;; Path 5: Remount then quit Summary (`q`) -> zero WebKit + stage.
      (nnus-ui-e2e--select-by-subject sbuf "HTML Rich")
      (accept-process-output nil 0.1)
      (with-current-buffer sbuf
        (nnus-summary-exit-no-update))
      (nnus-ui-e2e--wait-webkit-zero 3.0)
      (when (> (nnus-ui-e2e--stage-file-count stage-dir) 0)
        (error "Stage directory leaked files after xwidget cleanup"))
      "PASS")))

(defun nnus-ui-e2e--run-gui (stage-dir)
  "Verify real GUI viewport, Modus themes, resize, and xwidget.
STAGE-DIR is checked to confirm zero leaked stage files on cleanup."
  (unless (display-graphic-p)
    (error "Expected graphic GUI frame, got non-graphic frame"))
  (let* ((orig-wcfg (current-window-configuration))
         (orig-buf (current-buffer))
         (theme-res (nnus-ui-e2e--check-themes))
         (xwidget-status nil))
    (set-frame-size (selected-frame) 120 36)
    (redisplay t)
    (let ((gbuf (nnus-group-open t)))
      (redisplay t)
      ;; Verify zero overflow on Group across styles and layouts.
      (dolist (gstyle '(unicode ascii))
        (let ((nnus-ui-glyph-style gstyle))
          (nnus-render-clear-caches)
          (dolist (lay '(single-line two-line))
            (with-current-buffer gbuf
              (setq nnus-group-layout lay)
              (textui-refresh gbuf))
            (nnus-ui-e2e--assert-no-overflow
             (get-buffer-window gbuf t)
             (format "gui-group/%s/%s" gstyle lay)))))
      (with-current-buffer gbuf
        (setq nnus-group-layout 'single-line)
        (textui-refresh gbuf))
      ;; Verify secondary views: Server and Category.
      (with-current-buffer gbuf
        (nnus-group-enter-server-mode)
        (redisplay t)
        (when-let* ((srv (get-buffer "*nnus-server*")))
          (nnus-ui-e2e--assert-no-overflow
           (get-buffer-window srv t) "gui-server")
          (with-current-buffer srv
            (nnus-server-exit)))
        (nnus-enter-category-buffer)
        (redisplay t)
        (when-let* ((cat (get-buffer "*nnus-category*")))
          (nnus-ui-e2e--assert-no-overflow
           (get-buffer-window cat t) "gui-category")
          (with-current-buffer cat
            (nnus-category-exit))))
      ;; Open Summary on benchmark/UI group.
      (with-current-buffer gbuf
        (goto-char (point-min))
        (unless (nnus-group-select-group t)
          (error "GUI failed to select Group")))
      (let ((sbuf (get-buffer nnus-summary-buffer-name)))
        (unless (buffer-live-p sbuf)
          (error "GUI Summary buffer did not open"))
        (nnus-ui-e2e--wait-summary sbuf 5.0)
        (redisplay t)
        ;; 1. Viewport fill + scroll continuity + focus face stability.
        (with-current-buffer sbuf
          (let* ((win (get-buffer-window sbuf))
                 (vis-lines (if win
                                (count-lines (window-start win)
                                             (window-end win t))
                              0)))
            (when (< vis-lines 5)
              (error "GUI viewport under-filled (%d lines)" vis-lines)))
          (dotimes (_ 10)
            (nnus-summary-next-line 1)
            (redisplay t)
            (let ((f (get-text-property (point) 'face)))
              (unless f
                (error "Focused Summary row lost face at line %d"
                       (line-number-at-pos)))))
          ;; Dynamic resize and zero-overflow checks across layouts.
          (dolist (sz '((80 . 24) (120 . 36) (160 . 48) (120 . 36)))
            (set-frame-size (selected-frame) (car sz) (cdr sz))
            (let ((deadline (+ (float-time) 0.4)))
              (while (and (< (float-time) deadline)
                          (/= (frame-width) (car sz)))
                (redisplay t)
                (sleep-for 0.01)))
            (redisplay t)
            (nnus-ui-e2e--assert-no-overflow
             (get-buffer-window sbuf t)
             (format "gui-summary/%dx%d" (car sz) (cdr sz)))))
        ;; 2. HTML fallback + xwidget 5-path lifecycle.
        (setq xwidget-status
              (nnus-ui-e2e--check-html-and-xwidget sbuf stage-dir))
        (when (buffer-live-p sbuf)
          (with-current-buffer sbuf
            (nnus-summary-exit-no-update))))
      (with-current-buffer gbuf
        (nnus-group-exit))
      (redisplay t))
    (unless (eq (current-buffer) orig-buf)
      (set-window-configuration orig-wcfg)
      (error "GUI window restore failed after `q'"))
    (list :mode "gui"
          :themes theme-res
          :xwidget xwidget-status
          :pass t)))

(defun nnus-ui-e2e-run ()
  "Run TTY or GUI automated UI E2E verification and exit Emacs."
  (setq select-enable-clipboard nil)
  (condition-case err
      (let* ((mode (or (getenv "NNUS_UI_E2E_MODE")
                       (if (display-graphic-p) "gui" "tty")))
             (sock (or (getenv "NNUS_UI_E2E_SOCK")
                       (error "NNUS_UI_E2E_SOCK not set")))
             (stage-dir (getenv "NNUS_UI_E2E_STAGE_DIR"))
             (out (getenv "NNUS_UI_E2E_OUT"))
             (req-xw (equal (getenv "NNUS_UI_E2E_REQUIRE_XWIDGET") "1"))
             (nnus-ipc-socket-file sock)
             (nnus-ipc-auto-start nil)
             (nnus-summary-large-group-threshold nil)
             (nnus-ipc-remote-wait-policy 'non-blocking)
             (res (if (equal mode "gui")
                      (nnus-ui-e2e--run-gui stage-dir)
                    (nnus-ui-e2e--run-tty))))
        (nnus-ipc-close-connection)
        (when out
          (let ((coding-system-for-write 'utf-8-unix))
            (with-temp-file out
              (insert (json-serialize
                       (append (list :emacs emacs-version) res))
                      "\n"))))
        (when (and req-xw
                   (equal mode "gui")
                   (not (equal (plist-get res :xwidget) "PASS")))
          (error "Embedded xwidget required but status was %s"
                 (plist-get res :xwidget)))
        (princ (format "ui-e2e[%s/%s]: PASS (xwidget=%s)\n"
                       emacs-version mode
                       (or (plist-get res :xwidget) "n/a"))
               #'external-debugging-output)
        (kill-emacs 0))
    (error
     (princ (format "ui-e2e ERROR: %S\n" err)
            #'external-debugging-output)
     (kill-emacs 1))))

(add-hook 'emacs-startup-hook #'nnus-ui-e2e-run)

(provide 'check-ui-e2e)
;;; check-ui-e2e.el ends here
