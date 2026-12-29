;;; check-frame-latency.el --- Real GUI/TTY frame latency gate -*- lexical-binding: t; -*-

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

;; Live frame rendering and latency harness executed inside a real
;; PGTK GUI frame or real `-nw' TTY frame during release E2E testing.
;; Connects to an isolated sandbox `nnusd' seeded with 500 articles,
;; verifies 70-row Summary scroll P95 <= 16 ms, high-load Summary
;; commands <= 40 ms, and clean `q' window-configuration restore.

;;; Code:

(require 'cl-lib)
(require 'json)
(require 'nnus)
(require 'nnus-article)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-summary)
(require 'nnus-window)

(defun nnus-frame-bench--percentile (sorted pct)
  "Return percentile PCT (0..100) from non-empty SORTED list."
  (let* ((n (length sorted))
         (idx (min (1- n) (max 0 (floor (* (/ pct 100.0) (1- n)))))))
    (nth idx sorted)))

(defun nnus-frame-bench--ms (fn)
  "Run FN followed by `redisplay' and return elapsed milliseconds."
  (let ((t0 (float-time)))
    (funcall fn)
    (redisplay t)
    (* 1000.0 (- (float-time) t0))))

(defun nnus-frame-bench--median-ms (fn &optional setup teardown)
  "Return 3-run median elapsed milliseconds for FN.
When SETUP is non-nil, call SETUP before each timed run.  When
TEARDOWN is non-nil, call TEARDOWN after each timed run."
  (let (samples)
    (dotimes (_ 3)
      (when setup
        (funcall setup)
        (redisplay t))
      (push (nnus-frame-bench--ms fn) samples)
      (when teardown
        (funcall teardown)
        (redisplay t)))
    (nth 1 (sort samples #'<))))

(defun nnus-frame-bench--wait-summary (buf timeout)
  "Wait up to TIMEOUT seconds for `nnus-summary--view' in BUF."
  (let ((deadline (+ (float-time) timeout)))
    (while (and (buffer-live-p buf)
                (null (buffer-local-value 'nnus-summary--view buf))
                (< (float-time) deadline))
      (accept-process-output nil 0.02))
    (unless (and (buffer-live-p buf)
                 (buffer-local-value 'nnus-summary--view buf))
      (error "Timed out waiting for Summary view"))))

(defun nnus-frame-bench-run ()
  "Run live frame scroll/command benchmark and exit Emacs."
  (condition-case err
      (let* ((sock (or (getenv "NNUS_FRAME_SOCK")
                       (error "NNUS_FRAME_SOCK not set")))
             (out (getenv "NNUS_FRAME_BENCH_OUT"))
             (scroll-budget (string-to-number
                             (or (getenv "NNUS_FRAME_SCROLL_P95_MS")
                                 "16.0")))
             (cmd-budget (string-to-number
                          (or (getenv "NNUS_FRAME_CMD_MAX_MS")
                              "40.0")))
             (nnus-ipc-socket-file sock)
             (nnus-ipc-auto-start nil)
             (nnus-summary-large-group-threshold nil)
             (nnus-ipc-remote-wait-policy 'non-blocking)
             (frame-kind (if (display-graphic-p) "pgtk-gui" "tty"))
             (orig-wcfg (current-window-configuration))
             (orig-buf (current-buffer))
             (scroll-samples nil)
             (cmd-samples nil))
        ;; Open Group -> enter Summary on comp.frame.bench.
        (let ((gbuf (nnus-group-open t)))
          (redisplay t)
          (with-current-buffer gbuf
            (unless (nnus-group-select-group)
              (error "Failed to select benchmark group")))
          (let ((sbuf (get-buffer nnus-summary-buffer-name)))
            (unless (buffer-live-p sbuf)
              (error "Summary buffer did not open"))
            (nnus-frame-bench--wait-summary sbuf 5.0)
            (with-current-buffer sbuf
              (redisplay t)
              ;; Warm up JIT/font cache for 5 rows.
              (dotimes (_ 5)
                (nnus-summary-next-line 1)
                (redisplay t))
              (nnus-summary-beginning-of-buffer)
              (redisplay t)
              ;; Measure 70 consecutive scrolled rows.
              (garbage-collect)
              (dotimes (_ 70)
                (push (nnus-frame-bench--ms
                       (lambda () (nnus-summary-next-line 1)))
                      scroll-samples))
              ;; Measure 3-run median of high-load Summary commands.
              (garbage-collect)
              (push (cons "limit-subject"
                          (nnus-frame-bench--median-ms
                           (lambda ()
                             (nnus-summary-limit-to-subject "Bench"))
                           nil
                           #'nnus-summary-pop-limit))
                    cmd-samples)
              (push (cons "pop-limit"
                          (nnus-frame-bench--median-ms
                           #'nnus-summary-pop-limit
                           (lambda ()
                             (nnus-summary-limit-to-subject
                              "Bench"))))
                    cmd-samples)
              (push (cons "sort-author"
                          (nnus-frame-bench--median-ms
                           (lambda ()
                             (nnus-summary-sort-by-author nil))))
                    cmd-samples)
              (push (cons "sort-number"
                          (nnus-frame-bench--median-ms
                           (lambda ()
                             (nnus-summary-sort-by-number nil))))
                    cmd-samples)
              (push (cons "mark-read"
                          (nnus-frame-bench--median-ms
                           (lambda ()
                             (nnus-summary-mark-as-read-forward 1))))
                    cmd-samples)
              ;; Exit Summary and Group, verifying `q' restores window.
              (nnus-summary-exit-no-update)))
          (with-current-buffer gbuf
            (nnus-group-exit))
          (redisplay t))
        (unless (eq (current-buffer) orig-buf)
          (set-window-configuration orig-wcfg)
          (error "Window restore failed after exiting nnus"))
        (nnus-ipc-close-connection)
        (let* ((sorted (sort (copy-sequence scroll-samples) #'<))
               (p50 (nnus-frame-bench--percentile sorted 50))
               (p95 (nnus-frame-bench--percentile sorted 95))
               (smax (car (last sorted)))
               (cmax (apply #'max (mapcar #'cdr cmd-samples)))
               (report
                (list :emacs emacs-version
                      :frame frame-kind
                      :rows_scrolled (length sorted)
                      :scroll_p50_ms p50
                      :scroll_p95_ms p95
                      :scroll_max_ms smax
                      :cmd_max_ms cmax
                      :cmds (vconcat
                             (mapcar
                              (lambda (kv)
                                (list :name (car kv) :ms (cdr kv)))
                              (nreverse cmd-samples)))
                      :pass (if (and (<= p95 scroll-budget)
                                     (<= cmax cmd-budget))
                                t
                              :false))))
          (when out
            (let ((coding-system-for-write 'utf-8-unix))
              (with-temp-file out
                (insert (json-serialize report) "\n"))))
          (princ
           (format
            "frame-bench[%s/%s]: scroll p50=%.2fms p95=%.2fms (<=%.1f) cmd_max=%.2fms (<=%.1f)\n"
            emacs-version frame-kind p50 p95 scroll-budget
            cmax cmd-budget)
           #'external-debugging-output)
          (when (> p95 scroll-budget)
            (error "Scroll P95 %.2fms exceeded %.1fms budget"
                   p95 scroll-budget))
          (when (> cmax cmd-budget)
            (error "High-load command %.2fms exceeded %.1fms budget"
                   cmax cmd-budget)))
        (kill-emacs 0))
    (error
     (princ (format "frame-bench ERROR: %S\n" err)
            #'external-debugging-output)
     (kill-emacs 1))))

(add-hook 'emacs-startup-hook #'nnus-frame-bench-run)

(provide 'check-frame-latency)
;;; check-frame-latency.el ends here
