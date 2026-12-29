;;; nnus-summary-marks.el --- Summary marks, process, and catch-up -*- lexical-binding: t; -*-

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

;; Article marking commands (`d', `!', `?', `E', `M-u', `M k'), the
;; 25-command `M M <mark> <move>' precision marking matrix, Gnus
;; Process/Prefix (`#', `M P *', `T #', `M-&', `&') batching,
;; catch-up commands (`c', `Z *', `M C', `M h'), and ticked/dormant
;; reinsertion (`Y t', `Y d') for `*nnus-summary*'.
;;
;; Depends strictly on `nnus-summary-core' with forward declarations
;; for navigation exit helpers in `nnus-summary' (zero cycles).

;;; Code:

(require 'cl-lib)
(require 'nnus-ipc)
(require 'nnus-summary-core)
(require 'nnus-util)
(require 'seq)
(require 'subr-x)

(declare-function nnus-summary-exit "nnus-summary"
                  (&optional temporary no-update))
(declare-function nnus-summary-next-group "nnus-summary"
                  (&optional arg))
(declare-function nnus-summary-prev-group "nnus-summary"
                  (&optional arg))
(declare-function nnus-summary-open "nnus-summary" (&rest args))


(defun nnus-summary--move-after-mark (dir goto-unread-p)
  "Move point in DIR (`1' or `-1') after a mark command.
When GOTO-UNREAD-P is non-nil and `nnus-summary-goto-unread' permits,
jump to the next/previous unread article; otherwise move one row."
  (let ((want-unread (and goto-unread-p
                          nnus-summary-goto-unread
                          (not (eq nnus-summary-goto-unread 'never)))))
    (if want-unread
        (let* ((n (length nnus-summary-rows))
               (rel (- nnus-summary-anchor-index
                       nnus-summary-start-index))
               (hit nil)
               (i (+ rel dir)))
          ;; Fast local scan within current viewport before RPC.
          (while (and (>= i 0) (< i n) (not hit))
            (when (/= (logand (nnus-summary-row-mflags
                               (aref nnus-summary-rows i))
                              nnus-mflag-unread)
                      0)
              (setq hit (+ nnus-summary-start-index i)))
            (setq i (+ i dir)))
          (if hit
              (nnus-summary-goto-index hit)
            (nnus-summary-step-nav dir "unread" 1)))
      (nnus-summary-next-line dir))))

(defun nnus-summary-mark-forward (n op goto-unread-p)
  "Mark N articles forward (or backward if negative) with OP.
GOTO-UNREAD-P controls advancing to the next unread article."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((aid (nnus-summary-aid-at-point))
        (count (or n 1)))
    (unless aid
      (user-error "No article on current line"))
    (when (/= count 0)
      (let* ((dir (if (< count 0) -1 1))
             (abs-n (abs count))
             (res (nnus-summary-apply-marks
                   op (list :n count :current aid)))
             (done (length (or (plist-get res :resolved) []))))
        (when (> done 1)
          (nnus-summary-next-line (* dir (1- done))))
        (nnus-summary--move-after-mark dir goto-unread-p)
        (when (< done abs-n)
          (message "No more articles"))
        (- abs-n done)))))

(defun nnus-summary-mark-as-read-forward (&optional n)
  "Mark N articles as read forwards (backwards if N is negative)."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "read" t))

(defun nnus-summary-mark-as-read-backward (&optional n)
  "Mark N articles as read backwards."
  (interactive "p")
  (nnus-summary-mark-forward (- (or n 1)) "read" t))

(defun nnus-summary-tick-article-forward (&optional n)
  "Tick N articles forwards (backwards if N is negative)."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "tick" nil))

(defun nnus-summary-tick-article-backward (&optional n)
  "Tick N articles backwards."
  (interactive "p")
  (nnus-summary-mark-forward (- (or n 1)) "tick" nil))

(defun nnus-summary-mark-as-dormant (&optional n)
  "Mark N articles forward as dormant (backward if N is negative)."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "dormant" nil))

(defun nnus-summary-mark-as-expirable (&optional n)
  "Mark N articles forward as expirable (backward if N is negative)."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "expirable" t))

(defun nnus-summary-clear-mark-forward (&optional n)
  "Clear primary marks from N articles forward (backward if negative)."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "clear" nil))

(defun nnus-summary-clear-mark-backward (&optional n)
  "Clear primary marks from N articles backward."
  (interactive "p")
  (nnus-summary-mark-forward (- (or n 1)) "clear" nil))

(defun nnus-summary-mark-region-as-read (beg end &optional all)
  "Mark unread articles in region BEG..END as read.
With prefix argument ALL, also mark ticked and dormant articles."
  (interactive "r\nP")
  (let ((reg (nnus-summary-region-aids beg end)))
    (unless reg
      (user-error "No articles in region"))
    (let* ((res (nnus-summary-apply-marks
                 "read" (list :region reg) nil (and all t) t))
           (cnt (length (or (plist-get res :resolved) []))))
      (deactivate-mark)
      (message "Marked %d article%s as read"
               cnt (if (= cnt 1) "" "s")))))

(defun nnus-summary-kill-same-subject (&optional unmark)
  "Mark articles with the same normalized subject as read.
With positive prefix UNMARK, clear their primary marks instead.
With negative prefix UNMARK, tick them instead."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((num (and unmark (prefix-numeric-value unmark)))
           (op (cond
                ((null num) "read")
                ((< num 0) "tick")
                (t "clear")))
           (res (nnus-summary-apply-marks
                 op (list :current aid) "same-subject"))
           (cnt (length (or (plist-get res :resolved) []))))
      (when (null unmark)
        (nnus-summary--move-after-mark 1 t))
      (message "%d articles are marked as %s"
               cnt (pcase op
                     ("tick" "ticked")
                     ("clear" "unread")
                     (_ "read"))))))

;;;; `M M <mark> <move>' precision marking matrix (25 commands)

(defun nnus-summary--put-mark (op move)
  "Mark current article with OP and perform cursor MOVE.
MOVE is one of `stay', `next', `next-unread', `prev', `prev-unread'."
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary-apply-marks op (list :current aid))
    (pcase move
      ('next (nnus-summary-next-line 1))
      ('prev (nnus-summary-previous-line 1))
      ('next-unread (nnus-summary--move-after-mark 1 t))
      ('prev-unread (nnus-summary--move-after-mark -1 t))
      (_ nil))))

(defun nnus-summary-put-mark-as-read ()
  "Mark the current article as read without moving."
  (interactive)
  (nnus-summary--put-mark "read" 'stay))

(defun nnus-summary-put-mark-as-read-next ()
  "Mark the current article as read and move to the next article."
  (interactive)
  (nnus-summary--put-mark "read" 'next))

(defun nnus-summary-put-mark-as-read-next-unread ()
  "Mark the current article as read and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "read" 'next-unread))

(defun nnus-summary-put-mark-as-read-prev ()
  "Mark the current article as read and move to the previous article."
  (interactive)
  (nnus-summary--put-mark "read" 'prev))

(defun nnus-summary-put-mark-as-read-prev-unread ()
  "Mark the current article as read and move to the previous unread."
  (interactive)
  (nnus-summary--put-mark "read" 'prev-unread))

(defun nnus-summary-put-mark-as-unread ()
  "Mark the current article as unread without moving."
  (interactive)
  (nnus-summary--put-mark "clear" 'stay))

(defun nnus-summary-put-mark-as-unread-next ()
  "Mark the current article as unread and move to the next article."
  (interactive)
  (nnus-summary--put-mark "clear" 'next))

(defun nnus-summary-put-mark-as-unread-next-unread ()
  "Mark the current article as unread and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "clear" 'next-unread))

(defun nnus-summary-put-mark-as-unread-prev ()
  "Mark the current article as unread and move to the previous row."
  (interactive)
  (nnus-summary--put-mark "clear" 'prev))

(defun nnus-summary-put-mark-as-unread-prev-unread ()
  "Mark the current article as unread and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "clear" 'prev-unread))

(defun nnus-summary-put-mark-as-ticked ()
  "Mark the current article as ticked without moving."
  (interactive)
  (nnus-summary--put-mark "tick" 'stay))

(defun nnus-summary-put-mark-as-ticked-next ()
  "Mark the current article as ticked and move to the next article."
  (interactive)
  (nnus-summary--put-mark "tick" 'next))

(defun nnus-summary-put-mark-as-ticked-next-unread ()
  "Mark the current article as ticked and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "tick" 'next-unread))

(defun nnus-summary-put-mark-as-ticked-prev ()
  "Mark the current article as ticked and move to the previous row."
  (interactive)
  (nnus-summary--put-mark "tick" 'prev))

(defun nnus-summary-put-mark-as-ticked-prev-unread ()
  "Mark the current article as ticked and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "tick" 'prev-unread))

(defun nnus-summary-put-mark-as-dormant ()
  "Mark the current article as dormant without moving."
  (interactive)
  (nnus-summary--put-mark "dormant" 'stay))

(defun nnus-summary-put-mark-as-dormant-next ()
  "Mark the current article as dormant and move to the next article."
  (interactive)
  (nnus-summary--put-mark "dormant" 'next))

(defun nnus-summary-put-mark-as-dormant-next-unread ()
  "Mark the current article as dormant and move to the next unread."
  (interactive)
  (nnus-summary--put-mark "dormant" 'next-unread))

(defun nnus-summary-put-mark-as-dormant-prev ()
  "Mark the current article as dormant and move to the previous row."
  (interactive)
  (nnus-summary--put-mark "dormant" 'prev))

(defun nnus-summary-put-mark-as-dormant-prev-unread ()
  "Mark the current article as dormant and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "dormant" 'prev-unread))

(defun nnus-summary-put-mark-as-expirable ()
  "Mark the current article as expirable without moving."
  (interactive)
  (nnus-summary--put-mark "expirable" 'stay))

(defun nnus-summary-put-mark-as-expirable-next ()
  "Mark the current article as expirable and move to the next row."
  (interactive)
  (nnus-summary--put-mark "expirable" 'next))

(defun nnus-summary-put-mark-as-expirable-next-unread ()
  "Mark the current article as expirable and move to next unread."
  (interactive)
  (nnus-summary--put-mark "expirable" 'next-unread))

(defun nnus-summary-put-mark-as-expirable-prev ()
  "Mark the current article as expirable and move to previous row."
  (interactive)
  (nnus-summary--put-mark "expirable" 'prev))

(defun nnus-summary-put-mark-as-expirable-prev-unread ()
  "Mark the current article as expirable and move to previous unread."
  (interactive)
  (nnus-summary--put-mark "expirable" 'prev-unread))

(defun nnus-summary-mark-as-processable (&optional n unmark)
  "Set the `#` process mark on the next N articles (or active region).
When N is negative, mark backward.  When UNMARK is non-nil, clear the
process mark instead."
  (interactive "P")
  (if (and (null n) (use-region-p))
      (if unmark
          (nnus-summary-unmark-region (region-beginning) (region-end))
        (nnus-summary-mark-region (region-beginning) (region-end)))
    (let ((aid (nnus-summary-aid-at-point))
          (count (prefix-numeric-value n)))
      (unless aid
        (user-error "No article on current line"))
      (when (/= count 0)
        (let* ((op (cond
                    (unmark "clear")
                    (nnus-summary-process-mark-toggle "toggle")
                    (t "set")))
               (res (nnus-summary-process-rpc
                     op (list :n count :current aid)))
               (resolved (or (plist-get res :resolved) [])))
          (nnus-summary-apply-local-mflags
           resolved
           (lambda (mf)
             (pcase op
               ("clear"
                (logand mf (lognot nnus-mflag-processable)))
               ("toggle"
                (logxor mf nnus-mflag-processable))
               (_
                (logior mf nnus-mflag-processable)))))
          (nnus-summary-next-line count))))))

(defun nnus-summary-unmark-as-processable (&optional n)
  "Remove the `#` process mark from the next N articles (or region)."
  (interactive "P")
  (nnus-summary-mark-as-processable n t))

(defun nnus-summary-unmark-all-processable ()
  "Remove all `#` process marks in the current Summary buffer."
  (interactive)
  (let* ((res (nnus-summary-process-rpc "none"))
         (prev (or (plist-get res :resolved) [])))
    (nnus-summary-apply-local-mflags
     'all
     (lambda (mf)
       (logand mf (lognot nnus-mflag-processable))))
    (message "Unmarked %d process-marked article%s"
             (length prev) (if (= (length prev) 1) "" "s"))))

(defun nnus-summary-invert-processable ()
  "Invert `#` process marks across all articles in this Summary view."
  (interactive)
  (let ((res (nnus-summary-process-rpc "invert")))
    (nnus-summary-refresh-visible)
    (message "%d article%s process-marked"
             (or (plist-get res :count) 0)
             (if (eql (plist-get res :count) 1) "" "s"))))

(defun nnus-summary-save-process-mark ()
  "Push the current set of `#` process-marked articles onto the stack."
  (interactive)
  (let ((res (nnus-summary-process-rpc "push")))
    (message "Saved %d process mark%s (stack depth %d)"
             (or (plist-get res :count) 0)
             (if (eql (plist-get res :count) 1) "" "s")
             (or (plist-get res :stack_depth) 0))))

(defun nnus-summary-yank-process-mark ()
  "Pop the top saved `#` process mark set from the stack."
  (interactive)
  (let ((res (nnus-summary-process-rpc "pop")))
    (nnus-summary-refresh-visible)
    (message "Restored %d process mark%s (stack depth %d)"
             (or (plist-get res :count) 0)
             (if (eql (plist-get res :count) 1) "" "s")
             (or (plist-get res :stack_depth) 0))))

(defun nnus-summary-kill-process-mark ()
  "Push the current `#` process mark set onto the stack and clear it."
  (interactive)
  (let ((res (nnus-summary-process-rpc "kill")))
    (nnus-summary-apply-local-mflags
     'all
     (lambda (mf)
       (logand mf (lognot nnus-mflag-processable))))
    (message "Killed process marks (stack depth %d)"
             (or (plist-get res :stack_depth) 0))))

(defun nnus-summary-mark-buffer ()
  "Set the `#` process mark on every article in this Summary view."
  (interactive)
  (let ((res (nnus-summary-process-rpc "all")))
    (nnus-summary-apply-local-mflags
     'all
     (lambda (mf) (logior mf nnus-mflag-processable)))
    (message "Marked %d articles" (or (plist-get res :count) 0))))

(defun nnus-summary-mark-all-series ()
  "Set the `#` process mark on all articles in series order."
  (interactive)
  (let ((res (nnus-summary-process-rpc "series-all")))
    (nnus-summary-refresh-visible)
    (message "Marked %d articles in series order"
             (or (plist-get res :count) 0))))

(defun nnus-summary-mark-series ()
  "Set the `#` process mark on all articles in the current series."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary-process-rpc
                 "series" (list :current aid)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary-apply-local-mflags
       resolved
       (lambda (mf) (logior mf nnus-mflag-processable)))
      (message "Marked %d article%s in series"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-mark-sparse-series ()
  "Complete `#` process marks for every series with a marked article."
  (interactive)
  (let* ((res (nnus-summary-process-rpc "sparse"))
         (resolved (or (plist-get res :resolved) [])))
    (nnus-summary-refresh-visible)
    (message "Marked %d article%s across sparse series"
             (length resolved)
             (if (= (length resolved) 1) "" "s"))))

(defun nnus-summary-mark-thread ()
  "Set the `#` process mark on all articles downwards in this thread."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary-process-rpc
                 "thread-set" (list :current aid)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary-apply-local-mflags
       resolved
       (lambda (mf) (logior mf nnus-mflag-processable)))
      (message "Marked %d article%s in subthread"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-unmark-thread ()
  "Clear the `#` process mark on all articles downwards in thread."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((res (nnus-summary-process-rpc
                 "thread-clear" (list :current aid)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary-apply-local-mflags
       resolved
       (lambda (mf)
         (logand mf (lognot nnus-mflag-processable))))
      (message "Unmarked %d article%s in subthread"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-mark-region (beg end)
  "Set the `#` process mark on all articles between BEG and END."
  (interactive "r")
  (let ((reg (nnus-summary-region-aids beg end)))
    (unless reg
      (user-error "No articles in region"))
    (let* ((res (nnus-summary-process-rpc
                 "set" (list :region reg)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary-apply-local-mflags
       resolved
       (lambda (mf) (logior mf nnus-mflag-processable)))
      (deactivate-mark)
      (message "Marked %d article%s in region"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-unmark-region (beg end)
  "Remove the `#` process mark from all articles between BEG and END."
  (interactive "r")
  (let ((reg (nnus-summary-region-aids beg end)))
    (unless reg
      (user-error "No articles in region"))
    (let* ((res (nnus-summary-process-rpc
                 "clear" (list :region reg)))
           (resolved (or (plist-get res :resolved) [])))
      (nnus-summary-apply-local-mflags
       resolved
       (lambda (mf)
         (logand mf (lognot nnus-mflag-processable))))
      (deactivate-mark)
      (message "Unmarked %d article%s in region"
               (length resolved)
               (if (= (length resolved) 1) "" "s")))))

(defun nnus-summary-mark-by-regexp (regexp &optional unmark)
  "Set `#` process mark on articles whose subjects match REGEXP.
When UNMARK is non-nil, remove the process mark instead."
  (interactive "sMark (regexp): \nP")
  (let* ((res (nnus-summary-process-rpc
               "regexp" nil regexp "subject" (and unmark t)))
         (resolved (or (plist-get res :resolved) [])))
    (nnus-summary-apply-local-mflags
     resolved
     (lambda (mf)
       (if unmark
           (logand mf (lognot nnus-mflag-processable))
         (logior mf nnus-mflag-processable))))
    (message "%s %d article%s matching %s"
             (if unmark "Unmarked" "Marked")
             (length resolved)
             (if (= (length resolved) 1) "" "s")
             regexp)))

(defun nnus-summary-unmark-by-regexp (regexp)
  "Remove `#' process mark from articles matching REGEXP."
  (interactive "sUnmark (regexp): ")
  (nnus-summary-mark-by-regexp regexp t))

(defvar nnus-summary--batch-mark-commands
  '((nnus-summary-mark-as-read-forward . "read")
    (nnus-summary-mark-as-read-backward . "read")
    (nnus-summary-put-mark-as-read . "read")
    (nnus-summary-put-mark-as-read-next . "read")
    (nnus-summary-put-mark-as-read-next-unread . "read")
    (nnus-summary-put-mark-as-read-prev . "read")
    (nnus-summary-put-mark-as-read-prev-unread . "read")
    (nnus-summary-clear-mark-forward . "clear")
    (nnus-summary-clear-mark-backward . "clear")
    (nnus-summary-put-mark-as-unread . "clear")
    (nnus-summary-put-mark-as-unread-next . "clear")
    (nnus-summary-put-mark-as-unread-next-unread . "clear")
    (nnus-summary-put-mark-as-unread-prev . "clear")
    (nnus-summary-put-mark-as-unread-prev-unread . "clear")
    (nnus-summary-tick-article-forward . "tick")
    (nnus-summary-tick-article-backward . "tick")
    (nnus-summary-put-mark-as-ticked . "tick")
    (nnus-summary-put-mark-as-ticked-next . "tick")
    (nnus-summary-put-mark-as-ticked-next-unread . "tick")
    (nnus-summary-put-mark-as-ticked-prev . "tick")
    (nnus-summary-put-mark-as-ticked-prev-unread . "tick")
    (nnus-summary-mark-as-dormant . "dormant")
    (nnus-summary-put-mark-as-dormant . "dormant")
    (nnus-summary-put-mark-as-dormant-next . "dormant")
    (nnus-summary-put-mark-as-dormant-next-unread . "dormant")
    (nnus-summary-put-mark-as-dormant-prev . "dormant")
    (nnus-summary-put-mark-as-dormant-prev-unread . "dormant")
    (nnus-summary-mark-as-expirable . "expirable")
    (nnus-summary-put-mark-as-expirable . "expirable")
    (nnus-summary-put-mark-as-expirable-next . "expirable")
    (nnus-summary-put-mark-as-expirable-next-unread . "expirable")
    (nnus-summary-put-mark-as-expirable-prev . "expirable")
    (nnus-summary-put-mark-as-expirable-prev-unread . "expirable"))
  "Alist mapping Summary mark commands to batched `marks.apply' ops.")

(defun nnus-summary--run-command-on-aids (cmd aids)
  "Execute Summary command CMD across AIDS vector or list."
  (let ((saved-aid nnus-summary-anchor-aid)
        (saved-idx nnus-summary-anchor-index))
    (unwind-protect
        (seq-doseq (aid aids)
          (unless (nnus-summary-goto-aid-in-buffer aid)
            (let* ((page-h (nnus-summary-page-height))
                   (slice (nnus-summary-fetch-and-cache
                           :anchor aid
                           :before page-h
                           :after (* 2 page-h)))
                   (idx (plist-get slice :index)))
              (nnus-summary-apply-slice
               slice (max 0 (- idx (/ page-h 3))) page-h idx)))
          (let ((current-prefix-arg nil))
            (call-interactively cmd)))
      (when saved-aid
        (unless (nnus-summary-goto-aid-in-buffer saved-aid)
          (nnus-summary-show-index saved-idx))))))

(defun nnus-summary-universal-argument (&optional arg)
  "Execute a Summary command on all Process/Prefix target articles.
Precedence matches Gnus: numeric ARG > active region > `#` process
marks (pushed and cleared) > current article."
  (interactive "P")
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary-work-targets arg))
         (keys (read-key-sequence-vector "M-& "))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (if-let* ((mark-op (cdr (assq cmd
                                  nnus-summary--batch-mark-commands))))
        (let* ((res (nnus-summary-apply-marks mark-op targets))
               (cnt (length (or (plist-get res :resolved) []))))
          (when (use-region-p)
            (deactivate-mark))
          (message "Applied %s to %d article%s"
                   mark-op cnt (if (= cnt 1) "" "s")))
      (let* ((res (nnus-summary-process-rpc "list" targets))
             (aids (or (plist-get res :resolved) [])))
        (when (and (plist-get targets :process)
                   (> nnus-summary-process-count 0))
          (nnus-summary-process-rpc "kill")
          (nnus-summary-apply-local-mflags
           'all
           (lambda (mf)
             (logand mf (lognot nnus-mflag-processable)))))
        (when (use-region-p)
          (deactivate-mark))
        (nnus-summary--run-command-on-aids cmd aids)))))

(defun nnus-summary-execute-command
    (header regexp keys &optional backward)
  "Find articles whose HEADER matches REGEXP and run command KEYS.
With prefix argument BACKWARD, iterate matches in reverse order."
  (interactive
   (list
    (let ((completion-ignore-case t))
      (completing-read
       "Header name: "
       '("Subject" "From" "Date" "Lines" "Number" "Message-ID" "Any")
       nil t nil nil "Subject"))
    (read-string "Regexp: ")
    (read-key-sequence-vector "Command: ")
    current-prefix-arg))
  (let* ((cmd (keymap-lookup nil (key-description keys) t))
         (field (pcase (downcase header)
                  ("from" "author")
                  ("date" "date")
                  ("lines" "lines")
                  ("number" "artnum")
                  ("message-id" "mid")
                  ("any" "any")
                  (_ "subject"))))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (let* ((res (nnus-summary-process-rpc
                 "match" nil regexp field nil (and backward t)))
           (aids (or (plist-get res :resolved) [])))
      (if (= (length aids) 0)
          (message "No articles matching %s: %s" header regexp)
        (if-let* ((mark-op (cdr (assq cmd
                                      nnus-summary--batch-mark-commands))))
            (let* ((mres (nnus-summary-apply-marks
                          mark-op (list :article_ids aids)))
                   (cnt (length (or (plist-get mres :resolved) []))))
              (message "Applied %s to %d matching article%s"
                       mark-op cnt (if (= cnt 1) "" "s")))
          (nnus-summary--run-command-on-aids cmd aids)
          (message "Executed %s on %d matching article%s"
                   (key-description keys) (length aids)
                   (if (= (length aids) 1) "" "s")))))))

;;;; Catch-up commands (`c`, `Z c`, `Z C`, `Z n`, `Z p`, `M C`, `M h`)

(defun nnus-summary--apply-catchup-reply (buf vid scope res msg-fmt
                                              &optional on-done)
  "Apply asynchronous `marks.apply' reply RES for BUF and view VID.
Updates visible rows in O(viewport) for SCOPE (`\"all\"',
`\"unread-only\"', `\"from-here\"', or `\"to-here\"'), reports
MSG-FMT with the applied count, and calls ON-DONE when non-nil."
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (when (eql nnus-summary-view vid)
        (let* ((unread (plist-get res :unread))
               (pcount (plist-get res :process_count))
               (prev-pcount nnus-summary-process-count)
               (cnt (or (plist-get res :applied)
                        (length (or (plist-get res :resolved) [])))))
          (when (integerp unread)
            (setq nnus-summary-unread unread))
          (when (integerp pcount)
            (setq nnus-summary-process-count pcount))
          (cond
           ((equal scope "all")
            (nnus-summary-apply-local-mflags
             'all
             (lambda (mf) (nnus-summary-mflags-for-op mf "read"))))
           ((equal scope "unread-only")
            (nnus-summary-apply-local-mflags
             'all
             (lambda (mf)
               (if (and (/= 0 (logand mf nnus-mflag-unread))
                        (zerop (logand mf
                                       (logior nnus-mflag-ticked
                                               nnus-mflag-dormant))))
                   (nnus-summary-mflags-for-op mf "read")
                 mf))))
           (t
            (nnus-summary-refresh-visible)))
          (unless (nnus-summary-repaint-header)
            (nnus-summary-refresh-buffer buf)
            (nnus-summary-goto-index
             nnus-summary-anchor-index))
          (when (/= prev-pcount nnus-summary-process-count)
            (nnus-summary-repaint-footer))
          (message msg-fmt cnt (if (= cnt 1) "" "s"))
          (when on-done
            (funcall on-done)))))))

(defun nnus-summary--dispatch-catchup-async
    (targets scope include-protected msg-fmt &optional on-done)
  "Submit non-blocking bulk read-marking RPC for TARGETS and SCOPE.
INCLUDE-PROTECTED forwards `:include_protected', MSG-FMT formats the
completion echo-area notice, and ON-DONE runs after the daemon reply."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((buf (current-buffer))
         (vid nnus-summary-view)
         (params (list :view vid
                       :op "read"
                       :scope scope
                       :omit_resolved t)))
    (when targets
      (setq params (plist-put params :targets targets)))
    (when include-protected
      (setq params (plist-put params :include_protected t)))
    (nnus-summary-begin-view-op vid)
    (nnus-ipc-call-async
     "marks.apply"
     params
     (lambda (res _blob)
       (unwind-protect
           (nnus-summary--apply-catchup-reply
            buf vid scope res msg-fmt on-done)
         (nnus-summary-end-view-op vid)))
     (lambda (err)
       (unwind-protect
           (message "Catch-up failed: %s"
                    (or (and (listp err) (plist-get err :msg))
                        (format "%s" err)))
         (nnus-summary-end-view-op vid))))
    t))

(defun nnus-summary--catchup-with-continuation
    (&optional all quietly on-done)
  "Confirm and asynchronously catch up current Summary view.
With ALL non-nil, include ticked and dormant articles.  With QUIETLY
non-nil or `nnus-summary-confirm-catchup' nil, skip confirmation.
When dispatched, returns non-nil and invokes ON-DONE after completion."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (when (or quietly
            (not nnus-summary-confirm-catchup)
            (y-or-n-p
             (if all
                 "Mark absolutely all articles as read? "
               "Mark all unread articles as read? ")))
    (nnus-summary--dispatch-catchup-async
     nil
     (if all "all" "unread-only")
     nil
     "Marked %d article%s as read"
     on-done)))

(defun nnus-summary-catchup (&optional all quietly)
  "Asynchronously mark unread articles in the Summary view as read.
With prefix argument ALL, also mark ticked and dormant articles as
read.  When QUIETLY is non-nil or `nnus-summary-confirm-catchup' is
nil, skip confirmation.  Submits a non-blocking `marks.apply' request
and returns non-nil when dispatched, or nil if canceled."
  (interactive "P")
  (nnus-summary--catchup-with-continuation all quietly nil))

(defun nnus-summary-catchup-all (&optional quietly)
  "Asynchronously mark all articles in the Summary view as read.
When QUIETLY is non-nil, skip confirmation.  Returns non-nil when
the non-blocking `marks.apply' request is dispatched."
  (interactive "P")
  (nnus-summary--catchup-with-continuation t quietly nil))

(defun nnus-summary-catchup-from-here (&optional all)
  "Asynchronously mark unread articles from point to end as read.
With prefix argument ALL, also mark ticked and dormant articles.
Runs non-blocking via `marks.apply' and updates visible rows on
completion."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary--dispatch-catchup-async
     (list :current aid)
     "from-here"
     (and all t)
     "Marked %d article%s as read from here")))

(defun nnus-summary-catchup-to-here (&optional all)
  "Asynchronously mark unread articles before point as read.
With prefix argument ALL, also mark ticked and dormant articles.
Runs non-blocking via `marks.apply' and updates visible rows on
completion."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary--dispatch-catchup-async
     (list :current aid)
     "to-here"
     (and all t)
     "Marked %d article%s as read up to here")))

(defun nnus-summary-catchup-and-exit (&optional all quietly)
  "Asynchronously mark unread articles read, then exit Summary.
With prefix argument ALL, mark ticked and dormant articles too.
When QUIETLY is non-nil, skip confirmation.  Exits the Summary
buffer non-blockingly once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary--catchup-with-continuation
   all quietly #'nnus-summary-exit))

(defun nnus-summary-catchup-all-and-exit (&optional quietly)
  "Asynchronously mark all articles read, then exit Summary.
When QUIETLY is non-nil, skip confirmation.  Exits non-blockingly
once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary-catchup-and-exit t quietly))

(defun nnus-summary-catchup-and-goto-next-group (&optional all)
  "Asynchronously catch up current group and open next unread group.
With prefix argument ALL, mark ticked and dormant articles too.
Navigates non-blockingly once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary--catchup-with-continuation
   all nil #'nnus-summary-next-group))

(defun nnus-summary-catchup-and-goto-prev-group (&optional all)
  "Asynchronously catch up current group and open previous unread group.
With prefix argument ALL, mark ticked and dormant articles too.
Navigates non-blockingly once the `marks.apply' request finishes."
  (interactive "P")
  (nnus-summary--catchup-with-continuation
   all nil #'nnus-summary-prev-group))

;;;; Insert ticked / dormant articles into current view (`Y t`, `Y d`)

(defun nnus-summary--reopen-with-extra (ticked dormant label)
  "Reopen current view enabling TICKED and/or DORMANT inclusion.
LABEL is used in the echo-area feedback message."
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let ((prev-total nnus-summary-total)
        (anchor nnus-summary-anchor-aid)
        (screen-row (max 0 (- nnus-summary-anchor-index
                              nnus-summary-start-index)))
        (gid nnus-summary-gid)
        (all (nnus-summary-s-all (nnus-summary-st)))
        (last (nnus-summary-s-last (nnus-summary-st)))
        (eph (nnus-summary-s-ephemeral (nnus-summary-st)))
        (mode nnus-summary-layout-mode)
        (sort nnus-summary-sort)
        (ret nnus-summary-return-to)
        (inc-t (or ticked (nnus-summary-s-include-ticked (nnus-summary-st))))
        (inc-d (or dormant (nnus-summary-s-include-dormant (nnus-summary-st)))))
    (nnus-summary-open
     :group gid
     :all all
     :last last
     :ephemeral eph
     :include-ticked inc-t
     :include-dormant inc-d
     :mode mode
     :sort sort
     :return-to ret
     :auto-sync nil
     :anchor-aid anchor
     :screen-row screen-row
     :on-ready
     (lambda (buf)
       (with-current-buffer buf
         (let ((added (max 0 (- nnus-summary-total prev-total))))
           (if (> added 0)
               (message "Inserted %d %s article%s"
                        added label (if (= added 1) "" "s"))
             (message "No additional %s articles for this group"
                      label))))))))

(defun nnus-summary-insert-ticked-articles ()
  "Insert all ticked articles for this group into `*nnus-summary*'."
  (interactive)
  (nnus-summary--reopen-with-extra t nil "ticked"))

(defun nnus-summary-insert-dormant-articles ()
  "Insert all dormant articles for this group into `*nnus-summary*'."
  (interactive)
  (nnus-summary--reopen-with-extra nil t "dormant"))

(provide 'nnus-summary-marks)
;;; nnus-summary-marks.el ends here
