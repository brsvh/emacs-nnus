;;; nnus-window-tests.el --- Window shell, faces, and IPC tests -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-window.el', `nnus-faces.el', and persistent
;; connection / event / auto-reconnect behavior in `nnus-ipc.el'.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-window)
(require 'textui)

(define-derived-mode nnus-window-test--mode textui-mode "nnus-Test"
  "Minimal derived TextUI mode for window-shell tests.")

(defun nnus-window-test--render (_width)
  "Render a minimal TextUI frame from `textui-state'."
  (list (list :type :text
              :value (or (plist-get textui-state :label) "hello")
              :wrap 'greedy
              :align 'left)))

(ert-deftest nnus-faces-inherit-only-defined-core-faces-p ()
  "Verify every nnus face inherits only defined non-Gnus faces."
  (let ((faces (cl-loop for f in (face-list)
                        when (string-prefix-p "nnus-" (symbol-name f))
                        collect f)))
    (should (>= (length faces) 10))
    (dolist (f faces)
      (should-not (string-suffix-p "-face" (symbol-name f)))
      (let ((inh (face-attribute f :inherit nil nil)))
        (unless (eq inh 'unspecified)
          (dolist (parent (if (listp inh) inh (list inh)))
            (should (facep parent))
            (should-not
             (string-match-p "\\`\\(gnus\\|message\\|mm\\)-"
                             (symbol-name parent)))))))))

(ert-deftest nnus-window-role-order-and-restore-config-p ()
  "Verify role window creation, display routing, suspend, and quit."
  (let ((orig-buf (generate-new-buffer " *nnus-win-orig*"))
        (orig-alist display-buffer-alist)
        (nnus-window--saved-config nil))
    (unwind-protect
        (progn
          (delete-other-windows)
          (switch-to-buffer orig-buf)
          (let ((buf (nnus-window-open-role
                      'group "*nnus-test-group*"
                      #'nnus-window-test--mode
                      #'nnus-window-test--render
                      '(:label "groups"))))
            (should (buffer-live-p buf))
            (should (eq (current-buffer) buf))
            (should (eq (window-parameter (selected-window) 'nnus-role)
                        'group))
            (should (eq (window-dedicated-p (selected-window)) 'side))
            (should (equal (string-trim (buffer-string)) "groups"))
            ;; Suspend restores prior window without killing buffer.
            (nnus-window-suspend)
            (should (eq (current-buffer) orig-buf))
            (should (buffer-live-p buf))
            ;; Reopen and quit kills `*nnus-*' buffers and restores.
            (nnus-window-open-role
             'group "*nnus-test-group*"
             #'nnus-window-test--mode
             #'nnus-window-test--render
             '(:label "groups-2"))
            (should (equal (string-trim (buffer-string)) "groups-2"))
            (nnus-window-quit t)
            (should-not (buffer-live-p buf))
            (should (eq (current-buffer) orig-buf))))
      (setq display-buffer-alist orig-alist)
      (when (get-buffer "*nnus-test-group*")
        (kill-buffer "*nnus-test-group*"))
      (when (buffer-live-p orig-buf)
        (kill-buffer orig-buf)))))

(ert-deftest nnus-window-coalesced-refresh-batches-events-p ()
  "Verify repeated refresh requests coalesce into one redraw."
  (let* ((renders 0)
         (orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (render-fn
          (lambda (_w)
            (setq renders (1+ renders))
            (list (list :type :text
                        :value (format "count=%d" renders)
                        :wrap 'greedy
                        :align 'left)))))
    (unwind-protect
        (let ((buf (nnus-window-open-role
                    'group "*nnus-test-coalesce*"
                    #'nnus-window-test--mode
                    render-fn
                    nil)))
          (should (= renders 1))
          (dotimes (_ 50)
            (nnus-window-request-refresh buf 0.03))
          (sleep-for 0.08)
          (should (= renders 2))
          (nnus-window-quit t))
      (setq display-buffer-alist orig-alist)
      (when (get-buffer "*nnus-test-coalesce*")
        (kill-buffer "*nnus-test-coalesce*")))))

(ert-deftest nnus-ipc-event-hook-and-async-dispatch-p ()
  "Verify `KIND = e' events fire hooks and async replies invoke CB."
  (let* ((buf (nnus-ipc--make-process-buffer " *nnus-evt-test*"))
         (proc (make-pipe-process :name "nnus-evt-test"
                                  :noquery t
                                  :buffer buf
                                  :sentinel #'ignore))
         (events nil)
         (got-res nil)
         (nnus-ipc-event-functions
          (list (lambda (topic payload)
                  (push (cons topic payload) events)))))
    (set-process-filter proc #'ignore)
    (unwind-protect
        (let* ((cb-entry (cons 9 (list :done nil
                                       :async t
                                       :callback
                                       (lambda (r _b)
                                         (setq got-res r)))))
               (ev-json "{\"m\":\"group.counts\",\"p\":{\"rows\":[[1,2,0,5]]}}")
               (rp-json "{\"i\":9,\"r\":{\"ok\":true}}")
               (ev-frame
                (concat (format "%08x%08xe\n" (length ev-json) 0)
                        ev-json))
               (rp-frame
                (concat (format "%08x%08xr\n" (length rp-json) 0)
                        rp-json)))
          (process-put proc 'nnus-ipc-pending (list cb-entry))
          (nnus-ipc--filter proc (concat ev-frame rp-frame))
          (should (= (length events) 1))
          (should (equal (caar events) "group.counts"))
          (should-not got-res)
          (sleep-for 0.02)
          (should (equal (plist-get got-res :ok) t))
          (should (null (process-get proc 'nnus-ipc-pending))))
      (when (process-live-p proc)
        (delete-process proc))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(ert-deftest nnus-ipc-live-kill9-auto-reconnect-p ()
  "Verify `nnus-ipc-call' recovers automatically after daemon kill -9."
  (let ((nnusd (getenv "NNUSD_BIN")))
    (when (and nnusd
               (not (string-empty-p nnusd))
               (file-regular-p nnusd)
               (file-executable-p nnusd))
      (let* ((dir (make-temp-file "nnus-el-reconn-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (nnus-socket-file sock)
             (nnus-ipc-auto-start nil)
             (process-environment
              (cons (format "XDG_STATE_HOME=%s" dir)
                    (cons (format "XDG_DATA_HOME=%s" dir)
                          (cl-remove-if
                           (lambda (s)
                             (string-prefix-p "XDG_RUNTIME_DIR=" s))
                           process-environment))))
             (daemon nil)
             (spawn
              (lambda ()
                (let ((p (start-process
                          "nnusd-reconn" nil nnusd
                          "--foreground" "--socket" sock))
                      (deadline (+ (float-time) 5.0))
                      (ready nil))
                  (while (and (not ready)
                              (process-live-p p)
                              (< (float-time) deadline))
                    (if (file-exists-p sock)
                        (condition-case nil
                            (let ((probe (make-network-process
                                          :name "nnus-probe"
                                          :family 'local
                                          :service sock
                                          :noquery t)))
                              (delete-process probe)
                              (setq ready t))
                          (file-error (sleep-for 0.02)))
                      (sleep-for 0.02)))
                  p))))
        (unwind-protect
            (progn
              (setq daemon (funcall spawn))
              (should (file-exists-p sock))
              (let ((r1 (car (nnus-ipc-call "ping" '(:bytes 8)))))
                (should (eq (plist-get r1 :ok) t)))
              (let ((pid1 (process-id daemon)))
                (signal-process daemon 'SIGKILL)
                (let ((deadline (+ (float-time) 2.0)))
                  (while (and (process-live-p daemon)
                              (< (float-time) deadline))
                    (sleep-for 0.02)))
                (accept-process-output nil 0.05)
                ;; Restart daemon on the same socket.
                (setq daemon (funcall spawn))
                (let ((r2 (car (nnus-ipc-call "ping" '(:bytes 8)))))
                  (should (eq (plist-get r2 :ok) t))
                  (should-not (= (plist-get r2 :pid) pid1)))))
          (nnus-ipc-close-connection)
          (when (and daemon (process-live-p daemon))
            (signal-process daemon 'SIGTERM)
            (let ((deadline (+ (float-time) 2.0)))
              (while (and (process-live-p daemon)
                          (< (float-time) deadline))
                (sleep-for 0.02)))
            (when (process-live-p daemon)
              (delete-process daemon)))
          (ignore-errors (delete-directory dir t)))))))

(ert-deftest nnus-window-safe-split-falls-back-on-tiny-frame-p ()
  "Verify `nnus-window--ensure-role-window' survives split failures."
  (let ((orig-alist display-buffer-alist)
        (nnus-window--saved-config nil)
        (gbuf (get-buffer-create "*nnus-test-tiny-g*"))
        (sbuf (get-buffer-create "*nnus-test-tiny-s*"))
        (abuf (get-buffer-create "*nnus-test-tiny-a*")))
    (unwind-protect
        (cl-letf (((symbol-function 'split-window)
                   (lambda (&rest _)
                     (error "Window too small for splitting"))))
          (let ((gw (nnus-window--ensure-role-window 'group)))
            (set-window-buffer gw gbuf)
            (let ((sw (nnus-window--ensure-role-window 'summary)))
              (should (window-live-p sw))
              (set-window-buffer sw sbuf)
              (let ((aw (nnus-window--ensure-role-window 'article)))
                (should (window-live-p aw))
                (set-window-buffer aw abuf)))))
      (setq display-buffer-alist orig-alist)
      (dolist (b (list gbuf sbuf abuf))
        (when (buffer-live-p b)
          (kill-buffer b))))))

(provide 'nnus-window-tests)
;;; nnus-window-tests.el ends here
