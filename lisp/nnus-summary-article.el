;;; nnus-summary-article.el --- Summary article selection and reading -*- lexical-binding: t; -*-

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

;; Article display orchestration, reading history, article paging,
;; header and wash shortcuts, URL picking, button traversal, and mouse
;; selection commands for `*nnus-summary*'.
;;
;; Depends one-way on `nnus-article', `nnus-mime',
;; `nnus-summary-viewport', and `nnus-summary-marks'.

;;; Code:

(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'nnus-article)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-summary-core)
(require 'nnus-summary-marks)
(require 'nnus-summary-viewport)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)

;;;; Article window and selection synchronization

(defun nnus-summary-apply-article-selection (aid res)
  "Sync Summary row and unread counts after `article.get' RES for AID."
  (let ((new-unread (plist-get res :unread))
        (new-mflags (plist-get res :mflags))
        (fetched (eq (plist-get res :fetched_remote) t)))
    (when (integerp new-unread)
      (setq nnus-summary-unread new-unread)
      (unless (nnus-summary-repaint-header)
        (nnus-window-request-refresh (current-buffer) 0.05)))
    (cond
     ((integerp new-mflags)
      (nnus-summary-apply-local-mflags
       (vector aid) (lambda (_old) new-mflags)))
     (fetched
      (nnus-summary-apply-local-mflags
       (vector aid)
       (lambda (old) (logior old nnus-mflag-fetched)))))))

(defun nnus-summary--record-article-history (aid &optional no-history)
  "Record transition to AID and repaint active reading bar indicators.
When NO-HISTORY is non-nil, update current article without pushing."
  (nnus-summary-set-active-article aid no-history))

(defun nnus-summary--article-window (&optional ensure)
  "Return the live `*nnus-article*' window, opening one if ENSURE."
  (let* ((abuf (and (boundp 'nnus-article-buffer-name)
                    (get-buffer nnus-article-buffer-name)))
         (awin (and (buffer-live-p abuf)
                    (get-buffer-window abuf t))))
    (cond
     ((window-live-p awin) awin)
     (ensure
      (when (and (not (buffer-live-p abuf))
                 (nnus-summary-aid-at-point))
        (nnus-summary-select-article))
      (setq abuf (and (boundp 'nnus-article-buffer-name)
                      (get-buffer nnus-article-buffer-name)))
      (and (buffer-live-p abuf)
           (or (get-buffer-window abuf t)
               (let ((sw (selected-window))
                     (w (nnus-window-display-in-role abuf nil)))
                 (when (window-live-p sw)
                   (select-window sw))
                 w))))
     (t nil))))

(defun nnus-summary-get-article-window (&optional ensure)
  "Return the live `*nnus-article*' window, opening one when ENSURE."
  (nnus-summary--article-window ensure))

(defun nnus-summary--article-showing-current-p ()
  "Return non-nil if `*nnus-article*' has loaded the row at point."
  (let ((aid (nnus-summary-aid-at-point))
        (awin (nnus-summary--article-window nil)))
    (and aid
         (window-live-p awin)
         (eql aid (nnus-article-current-aid))
         (nnus-article-ready-p))))

(defun nnus-summary-select-article
    (&optional all-headers force raw charset no-history sync on-ready)
  "Select and display the article on the current Summary line.
ALL-HEADERS selects `'all' or `'standard' headers; FORCE redisplays
even when already shown; RAW requests raw RFC 5322 source; CHARSET
overrides MIME charset decoding; NO-HISTORY skips history push; SYNC
forces synchronous fetch; ON-READY runs when article display finishes."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary-set-active-article aid)
    (let* ((row (nnus-summary-row-at-point))
           (mflags (if row (nnus-summary-row-mflags row) 0))
           (fetched-p (/= (logand mflags nnus-mflag-fetched) 0))
           (subj (and row (nnus-summary-row-subject row)))
           (already (and (not force)
                         (not raw)
                         (null all-headers)
                         (null charset)
                         (nnus-summary--article-showing-current-p))))
      (if already
          (when-let* ((abuf (get-buffer nnus-article-buffer-name)))
            (when (and (functionp on-ready)
                       (nnus-article-ready-p abuf))
              (funcall on-ready abuf)))
        (nnus-summary--record-article-history aid no-history)
        (nnus-article-display
         (current-buffer) aid
         :select (not force)
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers all-headers
         :raw raw
         :charset charset
         :fetched-p fetched-p
         :sync sync
         :subject subj
         :on-ready on-ready))
      aid)))

(defun nnus-summary-goto-aid (aid)
  "Move Summary point to AID and return non-nil when found."
  (or (nnus-summary-goto-aid-in-buffer aid)
      (let* ((page-h (nnus-summary-page-height))
             (slice (nnus-summary-fetch-and-cache
                     :anchor aid
                     :before page-h
                     :after (* 2 page-h)))
             (idx (plist-get slice :index)))
        (unless (plist-get slice :fallback)
          (nnus-summary-apply-slice
           slice (max 0 (- idx (/ page-h 3))) page-h idx)
          t))))

;;;; Article selection navigation

(defun nnus-summary--select-step (dir pred count &optional local-unread)
  "Move via PRED in DIR by COUNT and select the landing article.
When LOCAL-UNREAD is non-nil and COUNT is 1, scan visible viewport
rows first for zero-RPC hot-cache cruise."
  (let ((found nil))
    (when (and local-unread (= (abs (or count 1)) 1)
               (> (length nnus-summary-rows) 0))
      (let* ((step (if (< (or count 1) 0) (- dir) dir))
             (n (length nnus-summary-rows))
             (rel (- nnus-summary-anchor-index
                     nnus-summary-start-index))
             (i (+ rel step)))
        (while (and (>= i 0) (< i n) (not found))
          (let ((r (aref nnus-summary-rows i)))
            (when (/= (logand (nnus-summary-row-mflags r)
                              nnus-mflag-unread)
                      0)
              (setq found (+ nnus-summary-start-index i))))
          (setq i (+ i step)))
        (when found
          (nnus-summary-goto-index found))))
    (let ((aid (if found
                   (nnus-summary-aid-at-point)
                 (nnus-summary-step-nav dir pred (or count 1)))))
      (when aid
        (nnus-summary-select-article)
        aid))))

(defun nnus-summary-next-unread-article (&optional n)
  "Select the Nth next unread article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step 1 "unread" (or n 1) t))

(defun nnus-summary-prev-unread-article (&optional n)
  "Select the Nth previous unread article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step -1 "unread" (or n 1) t))

(defun nnus-summary-next-article (&optional n)
  "Select the Nth next article in `*nnus-summary*'."
  (interactive "p")
  (let ((step (or n 1)))
    (if (= step 0)
        (nnus-summary-select-article)
      (let ((prev nnus-summary-anchor-index))
        (nnus-summary-next-line step)
        (if (eql prev nnus-summary-anchor-index)
            (message "No more articles")
          (nnus-summary-select-article))))))

(defun nnus-summary-prev-article (&optional n)
  "Select the Nth previous article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary-next-article (- (or n 1))))

(defun nnus-summary-first-unread-article ()
  "Select the first unread article in `*nnus-summary*'."
  (interactive)
  (let ((aid (nnus-summary-step-nav 1 "first-unread" 1)))
    (when aid
      (nnus-summary-select-article)
      aid)))

(defun nnus-summary-best-unread-article ()
  "Select the highest-scoring unread article in `*nnus-summary*'."
  (interactive)
  (let ((aid (nnus-summary-step-nav 1 "best" 1)))
    (when aid
      (nnus-summary-select-article)
      aid)))

(defun nnus-summary-next-unseen-article (&optional n)
  "Select the Nth next unseen article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step 1 "unseen" (or n 1)))

(defun nnus-summary-prev-unseen-article (&optional n)
  "Select the Nth previous unseen article in `*nnus-summary*'."
  (interactive "p")
  (nnus-summary--select-step -1 "unseen" (or n 1)))

(defun nnus-summary-next-same-subject (&optional n)
  "Select the Nth next article sharing the current subject."
  (interactive "p")
  (nnus-summary--select-step 1 "subject" (or n 1)))

(defun nnus-summary-prev-same-subject (&optional n)
  "Select the Nth previous article sharing the current subject."
  (interactive "p")
  (nnus-summary--select-step -1 "subject" (or n 1)))

(defun nnus-summary-goto-last-article ()
  "Jump to and display the previously selected article."
  (interactive)
  (let ((prev (pop (nnus-summary-s-article-history (nnus-summary-st)))))
    (unless prev
      (user-error "No previous article in history"))
    (unless (nnus-summary-goto-aid prev)
      (user-error "Previous article %d is not in current view" prev))
    (nnus-summary-select-article)))

(defun nnus-summary-pop-article (&optional n)
  "Pop N articles off reading history and display the target article."
  (interactive "p")
  (let ((count (max 1 (or n 1)))
        (st (nnus-summary-st))
        (target nil))
    (dotimes (_ count)
      (when (nnus-summary-s-article-history st)
        (setq target (pop (nnus-summary-s-article-history st)))))
    (unless target
      (user-error "Article history is empty"))
    (unless (nnus-summary-goto-aid target)
      (user-error "History article %d is not in current view" target))
    (nnus-summary-select-article nil nil nil nil t)))

(defun nnus-summary-kill-same-subject-and-select (&optional unmark)
  "Mark articles with the same subject as read and select next unread.
With positive UNMARK, clear marks; with negative UNMARK, tick them."
  (interactive "P")
  (nnus-summary-kill-same-subject unmark)
  (when (and (null unmark) (nnus-summary-aid-at-point))
    (nnus-summary-select-article)))

;;;; Article paging, scrolling, display, wash shortcuts, and URLs

(defun nnus-summary-next-page (&optional lines circular stop)
  "Show next page of the selected article, or select the next unread.
If the current Summary line is not yet displayed, select it first.
Optional numeric LINES scrolls that many lines instead of a page.
CIRCULAR wraps to the start of the article; STOP halts at end."
  (interactive "P")
  (unless (nnus-summary-aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t))
          (at-end nil))
      (when (window-live-p awin)
        (with-selected-window awin
          (if (pos-visible-in-window-p (point-max))
              (setq at-end t)
            (condition-case nil
                (if lines
                    (scroll-up (prefix-numeric-value lines))
                  (scroll-up-command))
              (end-of-buffer (setq at-end t))))))
      (when at-end
        (cond
         (stop
          (message "End of message"))
         (circular
          (nnus-summary-beginning-of-article))
         ((or lines
              (eq nnus-summary-end-of-article-action 'stop))
          (message "End of message"))
         ((or (eq nnus-summary-end-of-article-action 'next-article)
              (eq nnus-summary-goto-unread 'never))
          (nnus-summary-next-article 1))
         (t
          (nnus-summary-next-unread-article 1)))))))

(defun nnus-summary-prev-page (&optional lines move)
  "Show previous page of the selected article (or scroll LINES down).
When MOVE is non-nil and at the start of the article, select previous
unread article."
  (interactive "P")
  (unless (nnus-summary-aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t))
          (at-top nil))
      (when (window-live-p awin)
        (with-selected-window awin
          (if (pos-visible-in-window-p (point-min))
              (setq at-top t)
            (condition-case nil
                (if lines
                    (scroll-down (prefix-numeric-value lines))
                  (scroll-down-command))
              (beginning-of-buffer (setq at-top t))))))
      (when at-top
        (if move
            (nnus-summary-prev-unread-article 1)
          (message "Beginning of message"))))))

(defun nnus-summary-scroll-up (lines)
  "Scroll the current article up LINES lines (default 1).
If no article is selected, select the current Summary article first."
  (interactive "p")
  (unless (nnus-summary-aid-at-point)
    (user-error "No article to select"))
  (if (not (nnus-summary--article-showing-current-p))
      (nnus-summary-select-article)
    (let ((awin (nnus-summary--article-window t)))
      (when (window-live-p awin)
        (with-selected-window awin
          (condition-case nil
              (scroll-up (or lines 1))
            (end-of-buffer (message "End of message"))))))))

(defun nnus-summary-scroll-down (lines)
  "Scroll the current article down LINES lines (default 1)."
  (interactive "p")
  (nnus-summary-scroll-up (- (or lines 1))))

(defun nnus-summary-beginning-of-article ()
  "Scroll the displayed article to its beginning."
  (interactive)
  (let ((awin (nnus-summary--article-window t)))
    (when (window-live-p awin)
      (with-selected-window awin
        (goto-char (point-min))
        (set-window-start awin (point-min))))))

(defun nnus-summary-end-of-article ()
  "Scroll the displayed article to its end."
  (interactive)
  (let ((awin (nnus-summary--article-window t)))
    (when (window-live-p awin)
      (with-selected-window awin
        (goto-char (point-max))
        (recenter -1)))))

(defun nnus-summary-show-article (&optional arg)
  "Force redisplay of the current article in `*nnus-article*'.
Resets any transient washing toggles.  With numeric prefix ARG,
prompt for a charset override.  With a single prefix argument,
display all headers without folding; with a double prefix argument,
display raw RFC 5322 source."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (nnus-summary-set-active-article aid)
    (let* ((row (nnus-summary-row-at-point))
           (mflags (if row (nnus-summary-row-mflags row) 0))
           (fetched-p (/= (logand mflags nnus-mflag-fetched) 0)))
      (cond
       ((integerp arg)
        (let ((cs (nnus-mime-read-charset "Charset override: ")))
          (nnus-article-display
           (current-buffer) aid
           :select nil
           :view nnus-summary-view
           :group nnus-summary-gid
           :charset cs
           :reset-wash t
           :fetched-p fetched-p)))
       ((and (consp arg) (>= (car arg) 16))
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers 'all
         :raw t
         :reset-wash t
         :fetched-p fetched-p))
       (arg
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers 'all
         :quote-fold :false
         :reset-wash t
         :fetched-p fetched-p))
       (t
        (nnus-article-display
         (current-buffer) aid
         :select nil
         :view nnus-summary-view
         :group nnus-summary-gid
         :headers (if nnus-article-verbose-headers 'all 'standard)
         :reset-wash t
         :fetched-p fetched-p))))))

(defun nnus-summary-toggle-header (&optional arg)
  "Toggle between standard and full RFC 5322 headers in Article.
Positive ARG forces full headers; negative ARG forces standard."
  (interactive "P")
  (let* ((cur (nnus-article-headers-mode))
         (next (cond
                ((and (integerp arg) (> arg 0)) 'all)
                ((and (integerp arg) (< arg 0)) 'standard)
                ((eq cur 'all) 'standard)
                (t 'all))))
    (nnus-article-apply-headers-mode next)
    (message "Article headers: %s" next)))

(defun nnus-summary-verbose-headers (&optional arg)
  "Toggle permanent full RFC 5322 header display (`W v').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (let ((next (cond
               ((null arg) (not nnus-article-verbose-headers))
               ((eq arg '-) nil)
               ((and (integerp arg) (<= arg 0)) nil)
               (t t))))
    (setq nnus-article-verbose-headers next)
    (when (or (nnus-summary-aid-at-point)
              (get-buffer nnus-article-buffer-name))
      (nnus-article-apply-headers-mode (if next 'all 'standard)))
    (message "Permanent verbose headers: %s" (if next "on" "off"))
    next))

(defun nnus-summary-caesar-message (&optional arg)
  "Rotate the current article with a Caesar cipher.
Defaults to ROT13; optional numeric prefix ARG sets the shift."
  (interactive "P")
  (nnus-article-apply-caesar arg))

(defun nnus-summary-idna-message (&optional arg)
  "Toggle decoding IDNA (`xn--') domains in current article (`W i').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool :idna "IDNA decode" arg))

(defun nnus-summary-morse-message (&optional arg)
  "Toggle decoding Morse code in the current article (`W m').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool :morse "Morse decode" arg))

(defun nnus-summary-stop-page-breaking (&optional arg)
  "Toggle removing form-feed page breaks (`W l').
With prefix ARG, positive enables and non-positive disables."
  (interactive "P")
  (nnus-article-toggle-wash-bool
   :stop_page_break "Stop page breaking" arg))

(defun nnus-summary-select-article-buffer ()
  "Display the current article and select the `*nnus-article*' window."
  (interactive)
  (unless (nnus-summary--article-showing-current-p)
    (nnus-summary-select-article))
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (select-window awin)))

(defun nnus-summary-isearch-article (&optional regexp-p)
  "Run incremental forward search inside `*nnus-article*'.
With prefix argument REGEXP-P, use `isearch-forward-regexp'."
  (interactive "P")
  (nnus-summary-select-article-buffer)
  (if regexp-p
      (isearch-forward-regexp)
    (isearch-forward)))

(defun nnus-summary--pick-and-browse-url (secondary)
  "Collect URLs in `*nnus-article*' and open the chosen one.
With SECONDARY non-nil, use `browse-url-secondary-browser-function'."
  (let ((urls (nnus-article-collect-urls)))
    (if (null urls)
        (message "No URLs found in current article")
      (let ((url (if (= (length urls) 1)
                     (car urls)
                   (completing-read "Browse URL: " urls nil t nil nil
                                    (car urls)))))
        (if secondary
            (funcall browse-url-secondary-browser-function url)
          (browse-url url))))))

(defun nnus-summary-browse-url (&optional secondary)
  "Scan the displayed article for URLs and browse the chosen link.
With prefix argument SECONDARY, open with
`browse-url-secondary-browser-function'."
  (interactive "P")
  (if (nnus-summary--article-showing-current-p)
      (nnus-summary--pick-and-browse-url secondary)
    (nnus-summary-select-article
     nil nil nil nil nil nil
     (lambda (_buf)
       (nnus-summary--pick-and-browse-url secondary)))))

(defun nnus-summary-toggle-display-buttonized ()
  "Toggle clickable URL and fold buttons in `*nnus-article*'."
  (interactive)
  (setq nnus-article-display-buttonized
        (not nnus-article-display-buttonized))
  (nnus-article-set-buttonize-body nnus-article-display-buttonized)
  (message "Article buttonizing %s"
           (if nnus-article-display-buttonized "enabled" "disabled")))

(defun nnus-summary-button-forward (&optional n)
  "Move point in `*nnus-article*' to the Nth next button."
  (interactive "p")
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (with-selected-window awin
      (forward-button (or n 1) t))))

(defun nnus-summary-button-backward (&optional n)
  "Move point in `*nnus-article*' to the Nth previous button."
  (interactive "p")
  (let ((awin (nnus-summary--article-window t)))
    (unless (window-live-p awin)
      (user-error "No article window"))
    (with-selected-window awin
      (backward-button (or n 1) t))))

(defun nnus-mouse-pick-article (event)
  "Select the Summary article clicked by mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (select-window win)
      (when (integerp pos)
        (goto-char pos)
        (beginning-of-line)
        (let ((aid (nnus-summary-aid-at-point))
              (idx (nnus-summary-index-at-point)))
          (when aid
            (setq nnus-summary-anchor-aid aid
                  nnus-summary-anchor-index (or idx 0))
            (when (integerp idx)
              (nnus-summary-goto-index idx))
            (nnus-summary-select-article)))))))

;;;; Article and MIME hook integration

(defun nnus-summary--on-article-selected (summary-buf aid res)
  "Update SUMMARY-BUF after `article.get' RES returns for AID."
  (when (buffer-live-p summary-buf)
    (with-current-buffer summary-buf
      (nnus-summary-apply-article-selection aid res))))

(defun nnus-summary--on-mime-saved (summary-buf aid res)
  "Reflect `article.part' RES saved-mark update into SUMMARY-BUF for AID."
  (when (buffer-live-p summary-buf)
    (with-current-buffer summary-buf
      (let ((new-mf (plist-get res :mflags)))
        (if (integerp new-mf)
            (nnus-summary-apply-local-mflags
             (vector aid) (lambda (_old) new-mf))
          (nnus-summary-apply-local-mflags
           (vector aid)
           (lambda (old) (logior old nnus-mflag-saved))))))))

(defun nnus-summary--article-context (sum-hint aid-hint)
  "Return Summary context plist for SUM-HINT and AID-HINT."
  (let* ((sum
          (cond
           ((derived-mode-p 'nnus-summary-mode) (current-buffer))
           ((buffer-live-p sum-hint) sum-hint)
           (t (get-buffer nnus-summary-buffer-name))))
         (aid (or aid-hint
                  (and (buffer-live-p sum)
                       (with-current-buffer sum
                         (nnus-summary-aid-at-point)))))
         (view (and (buffer-live-p sum)
                    (buffer-local-value 'nnus-summary-view sum)))
         (gid (and (buffer-live-p sum)
                   (buffer-local-value 'nnus-summary-gid sum)))
         (gname (and (buffer-live-p sum)
                     (buffer-local-value 'nnus-summary-group-name sum)))
         (unread (and (buffer-live-p sum)
                      (buffer-local-value 'nnus-summary-unread sum)))
         (skind (and (buffer-live-p sum)
                     (nnus-summary-s-server-kind (nnus-summary-st sum))))
         (fetched-p
          (and aid (buffer-live-p sum)
               (with-current-buffer sum
                 (let ((row (nnus-summary-row-at-point)))
                   (and row
                        (eql (nnus-summary-row-aid row) aid)
                        (/= (logand (nnus-summary-row-mflags row)
                                    nnus-mflag-fetched)
                            0)))))))
    (list :summary sum
          :aid aid
          :view view
          :group gid
          :group-name gname
          :unread unread
          :server-kind skind
          :fetched-p fetched-p)))

(add-hook 'nnus-article-selected-functions
          #'nnus-summary--on-article-selected)
(add-hook 'nnus-mime-saved-functions
          #'nnus-summary--on-mime-saved)
(setq nnus-article-summary-context-function
      #'nnus-summary--article-context)

(provide 'nnus-summary-article)
;;; nnus-summary-article.el ends here
