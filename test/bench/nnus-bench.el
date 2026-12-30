;;; nnus-bench.el --- Batch benchmark runner for nnus -*- lexical-binding: t; -*-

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

;; Batch microbenchmark harness for the nnus Emacs Lisp frontend.
;; Measures IPC decoding and `stage/' file bypass performance and
;; writes JSON output to `NNUS_BENCH_OUT' when set, or to stdout.

;;; Code:

(require 'json)
(require 'nnus)
(require 'nnus-ipc)
(require 'subr-x)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(defun nnus-bench--make-frame (kind json-str &optional blob)
  "Construct a raw unibyte IPC frame from KIND, JSON-STR, and BLOB."
  (let ((j (encode-coding-string json-str 'utf-8))
        (b (or blob (unibyte-string))))
    (concat (encode-coding-string
             (format "%08x%08x%c\n" (length j) (length b) kind)
             'us-ascii)
            j b)))

(defun nnus-bench--summary-70-frame ()
  "Build a realistic 70-row Summary positional-array response frame."
  (let ((rows (make-vector 70 nil)))
    (dotimes (i 70)
      (aset rows i
            (vector (+ 100000 i)
                    (mod i 4)
                    0
                    1
                    (+ 1735000000 (* i 60))
                    (+ 12 (mod i 120))
                    (format "Alice Example %d <alice%d@example.org>"
                            i i)
                    (format "Re: [PATCH %d/70] Optimize nnus IPC path"
                            (1+ i))
                    0
                    0
                    2048
                    0)))
    (nnus-bench--make-frame
     ?r
     (json-serialize
      (list :i 1
            :r (list :snap 1
                     :anchor 100010
                     :index 120034
                     :total 347361
                     :rows rows))))))

(defun nnus-bench--run-summary-70 ()
  "Measure microseconds per 70-row Summary frame decode."
  (let* ((frame (nnus-bench--summary-70-frame))
         (iters 500)
         (buf (nnus-ipc--make-process-buffer " *nnus-bench-rx*"))
         (proc (make-pipe-process :name "nnus-bench"
                                  :noquery t
                                  :buffer buf))
         (nnus-ipc--dispatch-function #'ignore))
    (set-process-filter proc #'ignore)
    (unwind-protect
        (progn
          (dotimes (_ 20)
            (nnus-ipc--filter proc frame))
          (garbage-collect)
          (let ((t0 (float-time)))
            (dotimes (_ iters)
              (nnus-ipc--filter proc frame))
            (/ (* 1e6 (- (float-time) t0)) iters)))
      (when (process-live-p proc)
        (delete-process proc))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(defun nnus-bench--run-notify-10k ()
  "Measure microseconds per frame on a 10,000-frame event burst."
  (let* ((n 10000)
         (one (nnus-bench--make-frame
               ?e
               "{\"m\":\"group.counts\",\"p\":{\"rows\":[[12,341,2,347361]]}}"))
         (data (apply #'concat (make-list n one)))
         (len (length data))
         (buf (nnus-ipc--make-process-buffer " *nnus-bench-notify*"))
         (proc (make-pipe-process :name "nnus-bench-notify"
                                  :noquery t
                                  :buffer buf))
         (nnus-ipc--dispatch-function #'ignore))
    (set-process-filter proc #'ignore)
    (unwind-protect
        (progn
          (garbage-collect)
          (let ((t0 (float-time))
                (pos 0))
            (while (< pos len)
              (nnus-ipc--filter
               proc (substring data pos (min len (+ pos 65536))))
              (setq pos (+ pos 65536)))
            (/ (* 1e6 (- (float-time) t0)) n)))
      (when (process-live-p proc)
        (delete-process proc))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(defun nnus-bench--run-stage-1mib ()
  "Measure milliseconds to read a 1 MiB staged file into a buffer."
  (let* ((rt (getenv "XDG_RUNTIME_DIR"))
         (base (if (and rt
                        (not (string-empty-p rt))
                        (file-directory-p rt))
                   rt
                 temporary-file-directory))
         (file (expand-file-name
                (format "nnus-bench-1mib-%d" (emacs-pid)) base))
         (iters 20)
         (chunk (make-string (* 1024 1024) ?a)))
    (unwind-protect
        (progn
          (let ((coding-system-for-write 'binary))
            (with-temp-file file
              (set-buffer-multibyte nil)
              (insert chunk)))
          (with-temp-buffer
            (set-buffer-multibyte nil)
            (insert-file-contents-literally file))
          (garbage-collect)
          (let ((t0 (float-time)))
            (dotimes (_ iters)
              (with-temp-buffer
                (set-buffer-multibyte nil)
                (insert-file-contents-literally file)))
            (/ (* 1e3 (- (float-time) t0)) iters)))
      (ignore-errors (delete-file file)))))

(let* ((summary-us (nnus-bench--run-summary-70))
       (notify-us (nnus-bench--run-notify-10k))
       (stage-ms (nnus-bench--run-stage-1mib))
       (payload
        (concat
         (json-serialize
          `((suite . "elisp")
            (version . ,nnus-version)
            (ipc_summary_70_us . ,summary-us)
            (ipc_notify_10k_us_per_frame . ,notify-us)
            (ipc_stage_1mib_ms . ,stage-ms)))
         "\n"))
       (out-file (getenv "NNUS_BENCH_OUT")))
  (if (and out-file (not (string-empty-p out-file)))
      (with-temp-file out-file
        (insert payload))
    (princ payload)))

(provide 'nnus-bench)
;;; nnus-bench.el ends here
