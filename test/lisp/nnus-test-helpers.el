;;; nnus-test-helpers.el --- Shared ERT sandbox helpers for nnus -*- lexical-binding: t; -*-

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

;; Shared ERT test utilities for spawning isolated sandbox `nnusd'
;; daemons, polling Unix domain sockets, terminating daemons cleanly,
;; and waiting on asynchronous Summary views.  Lives strictly under
;; `test/lisp/' and is never installed into runtime `lisp/'.

;;; Code:

(require 'cl-lib)
(require 'subr-x)

(defvar nnus-summary--view)

(defun nnus-test-find-nnusd ()
  "Return executable `NNUSD_BIN' path when runnable, else nil."
  (let ((bin (getenv "NNUSD_BIN")))
    (when (and bin
               (not (string-empty-p bin))
               (file-regular-p bin)
               (file-executable-p bin))
      bin)))

(defun nnus-test-find-nnusctl (&optional nnusd)
  "Return executable `NNUSCTL_BIN', or sibling of NNUSD, else nil."
  (let ((bin (or (getenv "NNUSCTL_BIN")
                 (and nnusd
                      (expand-file-name
                       "nnusctl" (file-name-directory nnusd))))))
    (when (and bin
               (not (string-empty-p bin))
               (file-regular-p bin)
               (file-executable-p bin))
      bin)))

(defun nnus-test-sandbox-env (dir)
  "Build an isolated `process-environment' rooted at DIR."
  (let ((base (cl-remove-if
               (lambda (entry)
                 (string-prefix-p "XDG_RUNTIME_DIR=" entry))
               process-environment)))
    (append (list (format "XDG_CONFIG_HOME=%s" dir)
                  (format "XDG_STATE_HOME=%s" dir)
                  (format "XDG_DATA_HOME=%s" dir)
                  (format "XDG_CACHE_HOME=%s" dir))
            base)))

(defun nnus-test-wait-socket (sock daemon &optional timeout)
  "Wait up to TIMEOUT seconds for DAEMON to accept on SOCK."
  (let ((deadline (+ (float-time) (or timeout 5.0)))
        (ready nil))
    (while (and (not ready)
                (process-live-p daemon)
                (< (float-time) deadline))
      (if (file-exists-p sock)
          (condition-case nil
              (let ((probe (make-network-process
                            :name "nnus-test-probe"
                            :family 'local
                            :service sock
                            :noquery t)))
                (delete-process probe)
                (setq ready t))
            (file-error (sleep-for 0.02)))
        (sleep-for 0.02)))
    ready))

(defun nnus-test-start-daemon (name nnusd sock &optional db config)
  "Spawn sandbox `nnusd' NAME with NNUSD on SOCK, optional DB/CONFIG.
Return the live daemon process once SOCK accepts connections."
  (let ((args (list "--foreground" "--socket" sock)))
    (when db
      (setq args (append args (list "--db" db))))
    (when config
      (setq args (append args (list "--config" config))))
    (let ((proc (apply #'start-process name nil nnusd args)))
      (unless (nnus-test-wait-socket sock proc 5.0)
        (error "Daemon %s did not bind %s" name sock))
      proc)))

(defun nnus-test-stop-daemon (daemon)
  "Stop DAEMON gracefully with SIGTERM, falling back to kill."
  (when (and daemon (process-live-p daemon))
    (signal-process daemon 'SIGTERM)
    (let ((deadline (+ (float-time) 2.0)))
      (while (and (process-live-p daemon)
                  (< (float-time) deadline))
        (sleep-for 0.02)))
    (when (process-live-p daemon)
      (delete-process daemon))))

(defun nnus-test-wait-summary-open (buf &optional timeout)
  "Wait up to TIMEOUT seconds for `nnus-summary--view' in BUF."
  (let ((deadline (+ (float-time) (or timeout 2.0))))
    (while (and (buffer-live-p buf)
                (null (buffer-local-value 'nnus-summary--view buf))
                (< (float-time) deadline))
      (accept-process-output nil 0.02))
    (and (buffer-live-p buf)
         (buffer-local-value 'nnus-summary--view buf))))

(defun nnus-test-wait-pipe-done (proc &optional timeout)
  "Wait up to TIMEOUT seconds for asynchronous pipe PROC to finish."
  (let ((deadline (+ (float-time) (or timeout 3.0))))
    (while (and (processp proc)
                (process-live-p proc)
                (< (float-time) deadline))
      (accept-process-output proc 0.02))
    (when (processp proc)
      (accept-process-output nil 0.01))))

(defun nnus-test-kill-buffers (&optional names)
  "Kill live `*nnus-*' buffers listed in NAMES (or default UI buffers)."
  (dolist (name (or names '("*nnus-article*" "*nnus-summary*"
                            "*nnus-server*" "*nnus-browse*"
                            "*nnus-category*" "*nnus-group*")))
    (when-let* ((buf (get-buffer name)))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(provide 'nnus-test-helpers)
;;; nnus-test-helpers.el ends here
