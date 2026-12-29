;;; nnus-window.el --- Role window layout shell for nnus -*- lexical-binding: t; -*-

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

;; Role-based window management and lifecycle orchestration for nnus.
;; Enforces creating the dedicated role window and derived major mode
;; before calling `textui-open', routes `*nnus-*' buffers through
;; `display-buffer-alist', coalesces rapid background refreshes, and
;; restores the caller's window configuration on suspend or quit.

;;; Code:

(require 'nnus-ipc)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(defcustom nnus-window-group-width 32
  "Column width of the left `*nnus-group*' pane when split.
Used by `nnus-window-open-role' when arranging the group and
summary/article panes side by side."
  :type 'integer
  :set (lambda (sym val)
         (nnus-util-set-integer-range sym val 10))
  :group 'nnus-window)

(defcustom nnus-window-refresh-delay 0.1
  "Coalescing delay in seconds for background view refreshes.
Multiple daemon push events arriving within this window collapse into
a single anchor-preserving `textui-refresh' to keep typing responsive."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-min sym val 0))
  :group 'nnus-window)

(defvar nnus-window--saved-config nil
  "Window configuration saved before entering nnus.")

(defvar nnus-window--display-rule
  '("\\`\\*nnus-" (nnus-window-display-in-role))
  "Entry installed at the front of `display-buffer-alist'.")

(defvar-local nnus-window-role nil
  "Logical window role symbol owned by the current nnus buffer.")

(defvar-local nnus-window--refresh-timer nil
  "Pending coalesced refresh timer for the current nnus buffer.")

(defvar-local nnus-window--dirty nil
  "Non-nil when a hidden buffer missed a coalesced refresh.")

(defvar-local nnus-window-capture-anchor-function nil
  "Buffer-local function returning a semantic row anchor at point.
Invoked before a coalesced `textui-refresh' so point and scroll
position stay anchored after rows update.")

(defvar-local nnus-window-restore-anchor-function nil
  "Buffer-local function restoring point from a captured anchor.
Called with `(ANCHOR)' after `textui-refresh'; should return
non-nil when the anchor was found.")

(defun nnus-window--install-display-rule ()
  "Ensure `nnus-window--display-rule' leads `display-buffer-alist'."
  (unless (equal (car display-buffer-alist)
                 nnus-window--display-rule)
    (setq display-buffer-alist
          (cons nnus-window--display-rule
                (delete nnus-window--display-rule
                        display-buffer-alist)))))

(defun nnus-window-save-config ()
  "Save the current window configuration if not already saved."
  (unless nnus-window--saved-config
    (setq nnus-window--saved-config (current-window-configuration))))

(defun nnus-window-find-role (role &optional frame)
  "Return the live window on FRAME carrying `nnus-role' ROLE, or nil."
  (seq-find (lambda (win)
              (eq (window-parameter win 'nnus-role) role))
            (window-list frame 'no-minibuf)))

(defun nnus-window-assign (win role buffer)
  "Display BUFFER in WIN and tag WIN with `nnus-role' ROLE."
  (set-window-dedicated-p win nil)
  (set-window-buffer win buffer)
  (set-window-parameter win 'nnus-role role)
  (set-window-dedicated-p win 'side)
  win)

(defun nnus-window--safe-split (win size side)
  "Split WIN by SIZE on SIDE, falling back to WIN when too small."
  (condition-case nil
      (split-window win size side)
    (error win)))

(defun nnus-window--ensure-role-window (role)
  "Return or create the window assigned to ROLE on the current frame."
  (or (nnus-window-find-role role)
      (pcase role
        ('group
         (let ((reuse (or (nnus-window-find-role 'server)
                          (nnus-window-find-role 'browse)
                          (nnus-window-find-role 'category))))
           (if reuse
               (progn
                 (set-window-parameter reuse 'nnus-role 'group)
                 reuse)
             (delete-other-windows)
             (let ((win (selected-window)))
               (set-window-parameter win 'nnus-role 'group)
               win))))
        ((or 'server 'browse 'category)
         (let ((win (or (nnus-window-find-role 'category)
                        (nnus-window-find-role 'browse)
                        (nnus-window-find-role 'server)
                        (nnus-window-find-role 'group)
                        (selected-window))))
           (set-window-parameter win 'nnus-role role)
           win))
        ('summary
         (let* ((gwin (nnus-window-find-role 'group))
                (awin (nnus-window-find-role 'article))
                (win
                 (cond
                  (awin
                   (nnus-window--safe-split awin nil 'above))
                  (gwin
                   (let* ((w (min nnus-window-group-width
                                  (max 16
                                       (/ (frame-width) 3))))
                          (right (nnus-window--safe-split
                                  gwin w 'right)))
                     (unless (eq right gwin)
                       (window-preserve-size gwin t t))
                     right))
                  (t (selected-window)))))
           (set-window-parameter win 'nnus-role 'summary)
           win))
        ('article
         (let* ((swin (nnus-window-find-role 'summary))
                (gwin (nnus-window-find-role 'group))
                (win
                 (cond
                  (swin
                   (let ((h (max 6
                                 (floor (* (window-total-height swin)
                                           0.4)))))
                     (nnus-window--safe-split swin h 'below)))
                  (gwin
                   (let* ((w (min nnus-window-group-width
                                  (max 16
                                       (/ (frame-width) 3))))
                          (right (nnus-window--safe-split
                                  gwin w 'right)))
                     (unless (eq right gwin)
                       (window-preserve-size gwin t t))
                     right))
                  (t (selected-window)))))
           (set-window-parameter win 'nnus-role 'article)
           win))
        (_
         (let ((win (or (nnus-window-find-role 'summary)
                        (nnus-window-find-role 'article)
                        (selected-window))))
           (set-window-parameter win 'nnus-role role)
           win)))))

(defun nnus-window-display-in-role (buffer _alist)
  "Display nnus BUFFER in its role window for `display-buffer-alist'."
  (let* ((role (or (buffer-local-value 'nnus-window-role buffer)
                   'group))
         (win (nnus-window--ensure-role-window role)))
    (nnus-window-assign win role buffer)))

(defun nnus-window--cancel-refresh-timer ()
  "Cancel any pending coalesced refresh timer for the current buffer."
  (when (timerp nnus-window--refresh-timer)
    (cancel-timer nnus-window--refresh-timer))
  (setq nnus-window--refresh-timer nil))

(defun nnus-window-refresh-preserving-anchor (&optional buffer)
  "Refresh BUFFER with `textui-refresh' while preserving row anchor.
Restores both buffer point and each live window's semantic row
and relative scroll line offset."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (let* ((cap nnus-window-capture-anchor-function)
               (rest nnus-window-restore-anchor-function)
               (buf-anchor (and (functionp cap) (funcall cap)))
               (wins
                (mapcar
                 (lambda (win)
                   (let* ((pt (window-point win))
                          (ws (window-start win))
                          (off (save-excursion
                                 (goto-char pt)
                                 (if (<= ws (point))
                                     (count-lines
                                      ws (line-beginning-position))
                                   0)))
                          (w-anc (and (functionp cap)
                                      (save-excursion
                                        (goto-char pt)
                                        (funcall cap)))))
                     (list win off w-anc)))
                 (get-buffer-window-list buf nil t))))
          (textui-refresh buf)
          (when (and buf-anchor (functionp rest))
            (funcall rest buf-anchor))
          (dolist (entry wins)
            (let ((win (nth 0 entry))
                  (off (nth 1 entry))
                  (w-anc (nth 2 entry)))
              (when (and (window-live-p win)
                         (eq (window-buffer win) buf))
                (let ((new-pt (point)))
                  (when (and w-anc (functionp rest))
                    (save-excursion
                      (when (funcall rest w-anc)
                        (setq new-pt (point)))))
                  (set-window-point win new-pt)
                  (save-excursion
                    (goto-char new-pt)
                    (beginning-of-line)
                    (when (> off 0)
                      (forward-line (- off)))
                    (set-window-start win (point) t)))))))))))

(defun nnus-window--run-coalesced-refresh (buffer)
  "Execute one coalesced `textui-refresh' on BUFFER if still live."
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (setq nnus-window--refresh-timer nil)
      (if (or (get-buffer-window buffer t)
              (and (boundp 'textui--last-width)
                   textui--last-width))
          (progn
            (setq nnus-window--dirty nil)
            (condition-case-unless-debug err
                (nnus-window-refresh-preserving-anchor buffer)
              (error
               (message "nnus: refresh error: %s"
                        (error-message-string err)))))
        (setq nnus-window--dirty t)))))

(defun nnus-window-request-refresh (buffer &optional delay)
  "Schedule a coalesced `textui-refresh' for BUFFER after DELAY.
DELAY defaults to `nnus-window-refresh-delay' seconds."
  (when (buffer-live-p buffer)
    (with-current-buffer buffer
      (unless (timerp nnus-window--refresh-timer)
        (setq nnus-window--refresh-timer
              (run-at-time (or delay nnus-window-refresh-delay)
                           nil
                           #'nnus-window--run-coalesced-refresh
                           buffer))))))

(defun nnus-window-open-role
    (role buffer-name mode-fn render-fn &optional initial-state)
  "Open or reuse ROLE window with BUFFER-NAME, MODE-FN, and RENDER-FN.
Creates the role window and activates MODE-FN before calling
`textui-open' with INITIAL-STATE so TextUI always sees a live
window width.  Returns the opened buffer."
  (nnus-window--install-display-rule)
  (nnus-window-save-config)
  (let* ((buf (get-buffer-create buffer-name))
         (win nil))
    (with-current-buffer buf
      (unless (derived-mode-p mode-fn)
        (funcall mode-fn))
      (setq-local nnus-window-role role)
      (add-hook 'kill-buffer-hook
                #'nnus-window--cancel-refresh-timer nil t))
    (setq win (nnus-window-display-in-role buf nil))
    (select-window win)
    (textui-open buffer-name render-fn initial-state)
    buf))

(defun nnus-window-buffers ()
  "Return a list of all live `*nnus-*' buffers."
  (seq-filter (lambda (buf)
                (string-prefix-p "*nnus-" (buffer-name buf)))
              (buffer-list)))

(defun nnus-window-restore-config ()
  "Restore the window configuration saved before entering nnus."
  (when (window-configuration-p nnus-window--saved-config)
    (let ((cfg nnus-window--saved-config))
      (setq nnus-window--saved-config nil)
      (set-window-configuration cfg))))

(defun nnus-window-suspend ()
  "Suspend nnus by restoring the prior window layout without quitting."
  (interactive)
  (if (window-configuration-p nnus-window--saved-config)
      (let ((cfg nnus-window--saved-config))
        (setq nnus-window--saved-config nil)
        (set-window-configuration cfg))
    (bury-buffer)))

(defun nnus-window-quit (&optional keep-connection)
  "Close all `*nnus-*' buffers and restore the prior window layout.
Unless KEEP-CONNECTION is non-nil, also close the shared IPC
connection to `nnusd'."
  (interactive)
  (dolist (buf (nnus-window-buffers))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (nnus-window--cancel-refresh-timer))
      (kill-buffer buf)))
  (unless keep-connection
    (nnus-ipc-close-connection))
  (nnus-window-restore-config))

(defun nnus-window-fit-width (str max-width)
  "Truncate STR to MAX-WIDTH display columns with an ASCII fast path."
  (if (and (<= (string-bytes str) max-width)
           (= (string-bytes str) (length str)))
      str
    (truncate-string-to-width str max-width nil nil t)))

(defsubst nnus-window-str-width (str)
  "Return display column width of STR with an ASCII fast path."
  (if (= (string-bytes str) (length str))
      (length str)
    (string-width str)))

(defun nnus-window-block-delete (widget)
  "Clean up markers owned by TextUI block WIDGET."
  (dolist (key '(:from :to))
    (let ((marker (widget-get widget key)))
      (when (markerp marker)
        (set-marker marker nil)))))

(defun nnus-window-block-attach (widget from to)
  "Attach TextUI block WIDGET to existing buffer span FROM..TO."
  (widget-put widget :from (copy-marker from))
  (widget-put widget :to (copy-marker to))
  (widget-put widget :delete #'nnus-window-block-delete))

(defun nnus-window--newline-layout (_widget _width)
  "Return a single read-only newline separator for TextUI."
  (propertize "\n" 'read-only t 'front-sticky t))

(define-widget 'nnus-window-newline 'default
  "Single newline separator block widget shared by nnus views."
  :textui-layout #'nnus-window--newline-layout
  :textui-attach #'nnus-window-block-attach)

(provide 'nnus-window)
;;; nnus-window.el ends here
