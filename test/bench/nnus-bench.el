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
;; Writes JSON output to `NNUS_BENCH_OUT' when set, or to stdout.

;;; Code:

(require 'json)
(require 'nnus)
(require 'subr-x)

(unless noninteractive
  (user-error "Run this file in a batch Emacs process"))

(let* ((start (float-time))
       (_version nnus-version)
       (elapsed-us (* (- (float-time) start) 1e6))
       (payload (concat
                 (json-serialize
                  `((suite . "elisp")
                    (version . ,nnus-version)
                    (smoke_us . ,elapsed-us)))
                 "\n"))
       (out-file (getenv "NNUS_BENCH_OUT")))
  (if (and out-file (not (string-empty-p out-file)))
      (with-temp-file out-file
        (insert payload))
    (princ payload)))

(provide 'nnus-bench)
;;; nnus-bench.el ends here
