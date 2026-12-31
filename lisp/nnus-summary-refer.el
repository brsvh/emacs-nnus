;;; nnus-summary-refer.el --- Summary referral and regexp search -*- lexical-binding: t; -*-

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

;; Ancestor, references, thread, and Message-ID referral (`^', `A ^',
;; `A R', `A T', `M-^'), numeric/subject jumps (`G g', `j'), and
;; cross-article regexp search (`M-s M-s', `M-s M-r', `M-S', `M-R')
;; for `*nnus-summary*'.
;;
;; Depends one-way on `nnus-summary-core', `nnus-summary-viewport',
;; and `nnus-summary-article'.

;;; Code:

(require 'cl-lib)
(require 'nnus-ipc)
(require 'nnus-summary-article)
(require 'nnus-summary-core)
(require 'nnus-summary-viewport)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)

;;;; Point-only unread, viewport navigation, info, and article jumps

(defun nnus-summary-page-down (&optional arg)
  "Scroll forward one screen in `*nnus-summary*' (or ARG articles).
With numeric prefix ARG, advance by ARG logical articles."
  (interactive "P")
  (when (> nnus-summary-total 0)
    (let* ((vis-n (nnus-summary-visible-count))
           (step (if arg
                     (prefix-numeric-value arg)
                   (max 1 (- vis-n next-screen-context-lines))))
           (target (min (1- nnus-summary-total)
                        (+ nnus-summary-anchor-index step)))
           (new-start (min (max 0 (- nnus-summary-total vis-n))
                           (+ nnus-summary-start-index step))))
      (nnus-summary-show-index target (max 0 (- target new-start))))))

(defun nnus-summary-page-up (&optional arg)
  "Scroll backward one screen in `*nnus-summary*' (or ARG articles).
With numeric prefix ARG, move backward by ARG logical articles."
  (interactive "P")
  (when (> nnus-summary-total 0)
    (let* ((vis-n (nnus-summary-visible-count))
           (step (if arg
                     (prefix-numeric-value arg)
                   (max 1 (- vis-n next-screen-context-lines))))
           (target (max 0 (- nnus-summary-anchor-index step)))
           (new-start (max 0 (- nnus-summary-start-index step))))
      (nnus-summary-show-index target (max 0 (- target new-start))))))

(defun nnus-summary-wheel-down ()
  "Scroll down three articles in `*nnus-summary*' on mouse wheel."
  (interactive)
  (nnus-summary-page-down 3))

(defun nnus-summary-wheel-up ()
  "Scroll up three articles in `*nnus-summary*' on mouse wheel."
  (interactive)
  (nnus-summary-page-up 3))

(defun nnus-summary-beginning-of-buffer ()
  "Jump to the first article in the Summary snapshot."
  (interactive)
  (when (> nnus-summary-total 0)
    (nnus-summary-show-index 0 0)))

(defun nnus-summary-end-of-buffer ()
  "Jump to the last article in the Summary snapshot."
  (interactive)
  (when (> nnus-summary-total 0)
    (let ((page-h (nnus-summary-page-height)))
      (nnus-summary-show-index
       (1- nnus-summary-total) (max 0 (1- page-h))))))

(defun nnus-summary-recenter ()
  "Center the current article row inside the Summary window."
  (interactive)
  (when (> nnus-summary-total 0)
    (let ((mid (/ (nnus-summary-visible-count) 2)))
      (nnus-summary-show-index nnus-summary-anchor-index mid))))

(defun nnus-summary-expand-window (&optional arg)
  "Toggle `*nnus-summary*' taking up the full Emacs frame.
With prefix argument ARG, restore the split role layout."
  (interactive "P")
  (let ((st (nnus-summary-st)))
    (if (or arg (window-configuration-p
                 (nnus-summary-s-expanded-config st)))
        (when (window-configuration-p
               (nnus-summary-s-expanded-config st))
          (let ((cfg (nnus-summary-s-expanded-config st)))
            (setf (nnus-summary-s-expanded-config st) nil)
            (set-window-configuration cfg)))
      (setf (nnus-summary-s-expanded-config st)
            (current-window-configuration))
      (delete-other-windows)))
  (nnus-summary-on-resize))

(defun nnus-summary-symbolic-argument (char)
  "Read symbolic prefix CHAR and execute the following Summary command."
  (interactive "cSymbolic argument: ")
  (let* ((nnus-summary-symbolic-arg char)
         (keys (read-key-sequence-vector
                (format "Symbolic (%c)- " char)))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (call-interactively cmd)))

(defun nnus-summary-describe-group (&optional refresh)
  "Describe the current newsgroup in the echo area.
With prefix argument REFRESH, dispatch a non-blocking background
`LIST NEWSGROUPS' job and display the result when it completes."
  (interactive "P")
  (unless nnus-summary-gid
    (user-error "No active group in summary"))
  (let* ((gid nnus-summary-gid)
         (name nnus-summary-group-name)
         (res (car (nnus-ipc-call
                    "group.describe"
                    (list :groups (vector gid)
                          :refresh (if refresh t :false)))))
         (rows (plist-get res :rows))
         (jobs (plist-get res :jobs))
         (skipped (plist-get res :refresh_skipped))
         (desc (and (vectorp rows)
                    (> (length rows) 0)
                    (aref (aref rows 0) 1)))
         (has-jobs (and (vectorp jobs) (> (length jobs) 0))))
    (when (and has-jobs
               (nnus-ipc-should-wait-p
                (and refresh t) (null desc)))
      (let ((wait (nnus-ipc-wait-jobs
                   jobs nil (format "Describing %s" name))))
        (when (eq (plist-get wait :status) 'done)
          (let* ((fresh (car (nnus-ipc-call
                              "group.describe"
                              (list :groups (vector gid)
                                    :refresh :false))))
                 (frows (plist-get fresh :rows)))
            (when (and (vectorp frows) (> (length frows) 0))
              (setq desc (aref (aref frows 0) 1)
                    has-jobs nil))))))
    (cond
     (has-jobs
      (message "%s: %s (refreshing in background...)"
               name (or desc "(fetching...)")))
     ((equal skipped "cold_auth")
      (message "%s: %s (cached; C-u to refresh)"
               name (or desc "(no description)")))
     ((and (stringp desc) (not (string-empty-p desc)))
      (message "%s: %s" name desc))
     (t
      (message "%s: no description available" name)))))

(defun nnus-summary-describe-briefly ()
  "Display a brief summary of `*nnus-summary*' keybindings."
  (interactive)
  (message "%s"
           (concat
            "C-n/C-p scroll, M-n/M-p unread, G g goto, "
            "M-g rescan, C-x C-s reselect, = expand, "
            "q exit, Q quit-no-update, Z N/P next/prev group")))

(defun nnus-summary-save-newsrc ()
  "Confirm durable state persistence in `nnusd'."
  (interactive)
  (message "All nnus group and mark state is durably persisted"))

(defun nnus-summary-next-unread-subject (&optional n)
  "Move point to the Nth next unread subject without selecting it."
  (interactive "p")
  (nnus-summary-step-nav 1 "unread" (or n 1)))

(defun nnus-summary-prev-unread-subject (&optional n)
  "Move point to the Nth previous unread subject without selecting it."
  (interactive "p")
  (nnus-summary-step-nav -1 "unread" (or n 1)))

(defun nnus-summary-goto-subject (article)
  "Move point to ARTICLE (article number or `aid') in `*nnus-summary*'."
  (interactive "nArticle number (or negative for aid): ")
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((page-h (nnus-summary-page-height))
         (slice
          (if (< article 0)
              (nnus-summary-fetch-and-cache
               :anchor (- article)
               :before page-h
               :after (* 2 page-h))
            (condition-case nil
                (nnus-summary-fetch-and-cache
                 :artnum article
                 :before page-h
                 :after (* 2 page-h))
              (nnus-ipc-rpc-error
               (nnus-summary-fetch-and-cache
                :anchor article
                :before page-h
                :after (* 2 page-h))))))
         (idx (plist-get slice :index)))
    (when (plist-get slice :fallback)
      (user-error "Article %d is not in the current view" article))
    (nnus-summary-apply-slice
     slice (max 0 (- idx (/ page-h 3))) page-h idx)))

(defun nnus-summary-goto-article (article &optional all-headers)
  "Jump to ARTICLE (number, negative `aid', or Message-ID) and display.
With prefix argument ALL-HEADERS, show all RFC 5322 headers."
  (interactive
   (list (read-string "Article number or Message-ID: ")
         current-prefix-arg))
  (let ((spec (string-trim (if (stringp article)
                               article
                             (format "%s" article)))))
    (when (string-empty-p spec)
      (user-error "Article specification must not be empty"))
    (if (string-match-p "\\`-?[0-9]+\\'" spec)
        (progn
          (nnus-summary-goto-subject (string-to-number spec))
          (nnus-summary-select-article
           (if all-headers 'all nil) t))
      (nnus-summary-refer-article spec))))

;;;; Ancestor, references, thread, and Message-ID referral

(defun nnus-summary--unhex-message-id (str)
  "Decode `%XX' hex escapes in STR when no `@' sign is present."
  (if (string-match-p "@" str)
      str
    (replace-regexp-in-string
     "%\\([0-9A-Fa-f][0-9A-Fa-f]\\)"
     (lambda (m)
       (char-to-string (string-to-number (match-string 1 m) 16)))
     str t t)))

(defun nnus-summary--normalize-message-id (message-id)
  "Normalize MESSAGE-ID into bracketed `<id>' form or signal an error."
  (let* ((raw (string-trim (or message-id "")))
         (no-scheme (if (string-match "\\`[Nn][Ee][Ww][Ss]:" raw)
                        (substring raw (match-end 0))
                      raw))
         (unhex (nnus-summary--unhex-message-id no-scheme))
         (bare (string-trim unhex "[ \t\r\n<]+" "[ \t\r\n>]+")))
    (when (or (string-empty-p bare)
              (string-match-p "[ \t\r\n]" bare))
      (user-error "Invalid Message-ID: %s" (or message-id "")))
    (concat "<" bare ">")))

(defun nnus-summary--adopt-snap-at-aid (next-snap target-aid)
  "Adopt NEXT-SNAP and jump directly to TARGET-AID in one slice fetch."
  (let ((page-h (nnus-summary-page-height))
        (st (nnus-summary-st)))
    (setf nnus-summary-snap next-snap
          nnus-summary-snap-next nil
          nnus-summary-pending-new 0
          (nnus-summary-s-window-cache st) nil
          (nnus-summary-s-rows-widget st) nil
          (nnus-summary-s-footer-widget st) nil)
    (let* ((slice (nnus-summary-fetch-and-cache
                   :anchor target-aid
                   :before page-h
                   :after (* 2 page-h)))
           (idx (plist-get slice :index))
           (start (max 0 (- idx (/ page-h 3)))))
      (nnus-summary-apply-slice slice start page-h idx)
      (not (plist-get slice :fallback)))))

(defun nnus-summary--clear-refer-status ()
  "Clear any active `referring' header status badge."
  (when (and nnus-summary-status
             (string-prefix-p "referring #" nnus-summary-status))
    (setq nnus-summary-status nil)
    (unless (nnus-summary-repaint-header)
      (nnus-window-request-refresh (current-buffer)))))

(defun nnus-summary-apply-refer-outcome (mode payload select-p)
  "Apply `article.refer' PAYLOAD for MODE in the active Summary buffer.
When SELECT-P is non-nil, jump to `:target_article_id' and display it."
  (nnus-summary--clear-refer-status)
  (let ((err (plist-get payload :error))
        (snap (plist-get payload :snap))
        (aids (or (plist-get payload :article_ids) []))
        (target (plist-get payload :target_article_id))
        (referred (or (plist-get payload :referred) 0))
        (absent (or (plist-get payload :marked_absent) 0))
        (skipped (or (plist-get payload :skipped_cooldown) 0))
        (trunc (eq (plist-get payload :truncated) t))
        (rem-abs (eq (plist-get payload :remote_absent) t)))
    (cond
     (err
      (message "Referral failed: %s" err)
      nil)
     (t
      (when (and (integerp snap)
                 (not (eql snap nnus-summary-snap)))
        (if (and select-p (integerp target))
            (nnus-summary--adopt-snap-at-aid snap target)
          (nnus-summary-adopt-snap snap t)))
      (if select-p
          (cond
           ((integerp target)
            (when (nnus-summary-goto-aid target)
              (nnus-summary-select-article))
            (when rem-abs
              (message
               "Referred article %d (older ancestor unavailable)"
               target))
            target)
           ((or rem-abs (> (+ absent skipped) 0))
            (message "Article unavailable on server (430)")
            nil)
           (t
            (message "%s" (if (equal mode "parent")
                              "No parent article"
                            "No such article"))
            nil))
        (let* ((count (length aids))
               (missing (+ absent skipped))
               (extra
                (concat
                 (if (> referred 0)
                     (format ", %d fetched" referred)
                   "")
                 (if (> missing 0)
                     (format ", %d unavailable" missing)
                   "")
                 (if trunc ", truncated" ""))))
          (cond
           ((and (equal mode "references") (= count 0) (> missing 0))
            (message "Referenced articles unavailable on server (430)"))
           ((and (equal mode "references") (= count 0))
            (message "No referenced articles"))
           ((equal mode "references")
            (message "Referred %d referenced article%s%s"
                     count (if (= count 1) "" "s") extra))
           (t
            (message "Referred thread (%d article%s%s)"
                     count (if (= count 1) "" "s") extra)))
          aids))))))

(defun nnus-summary--run-refer (mode params select-p label)
  "Invoke `article.refer' for MODE with PARAMS without blocking Emacs.
SELECT-P requests jumping to and displaying `:target_article_id'.
LABEL describes the operation in status messages."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((res (car (nnus-ipc-call "article.refer" params))))
    (if (eq (plist-get res :done) t)
        (nnus-summary-apply-refer-outcome mode res select-p)
      (let ((job (plist-get res :job))
            (vid nnus-summary-view))
        (setq nnus-summary-refer-pending
              (list :job job :view vid :mode mode
                    :select-p select-p :event nil)
              nnus-summary-status
              (format "referring #%d..." job))
        (unless (nnus-summary-repaint-header)
          (nnus-window-request-refresh (current-buffer)))
        (if (nnus-ipc-should-wait-p t nil)
            (progn
              (nnus-ipc-wait-jobs job nil label)
              (when (and nnus-summary-refer-pending
                         (eql (plist-get nnus-summary-refer-pending
                                         :job)
                              job)
                         (plist-get nnus-summary-refer-pending :event))
                (let ((ev (plist-get nnus-summary-refer-pending
                                     :event)))
                  (setq nnus-summary-refer-pending nil)
                  (nnus-summary-apply-refer-outcome
                   mode ev select-p))))
          (message "%s (job #%d)..." label job)
          job)))))

;;;###autoload
(defun nnus-summary-refer-parent-article (&optional n)
  "Refer and select the parent of the current article (`^', `A ^').
With positive numeric argument N, refer parent N times.  With
negative numeric argument -N, jump directly to the |N|-th ancestor."
  (interactive "p")
  (let ((aid (nnus-summary-aid-at-point))
        (depth (if (or (null n) (= n 0)) 1 n)))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "parent"
     (list :mode "parent"
           :article_id aid
           :depth depth
           :view nnus-summary-view)
     t "Referring parent article")))

;;;###autoload
(defun nnus-summary-refer-references ()
  "Fetch all articles listed in the current article's References (`A R')."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "references"
     (list :mode "references"
           :article_id aid
           :view nnus-summary-view)
     nil "Referring referenced articles")))

;;;###autoload
(defun nnus-summary-refer-thread (&optional limit)
  "Fetch all articles in the current thread (`A T').
Numeric prefix LIMIT overrides `nnus-summary-refer-thread-limit'.  A
non-numeric prefix argument (`C-u A T') toggles server-wide
cross-group lookup relative to `nnus-summary-refer-thread-use-search'."
  (interactive "P")
  (let* ((aid (nnus-summary-aid-at-point))
         (toggle-p (and limit (not (numberp limit))))
         (server-wide (if toggle-p
                          (not nnus-summary-refer-thread-use-search)
                        nnus-summary-refer-thread-use-search))
         (eff-limit
          (cond
           ((numberp limit) (max 1 limit))
           ((integerp nnus-summary-refer-thread-limit)
            (max 1 nnus-summary-refer-thread-limit))
           (t 50000))))
    (unless aid
      (user-error "No article at point"))
    (nnus-summary--run-refer
     "thread"
     (list :mode "thread"
           :article_id aid
           :limit eff-limit
           :server_wide (if server-wide t :false)
           :view nnus-summary-view)
     nil "Referring thread")))

;;;###autoload
(defun nnus-summary-refer-article (message-id)
  "Fetch and select the article identified by MESSAGE-ID (`M-^')."
  (interactive "sMessage-ID: ")
  (let ((mid (nnus-summary--normalize-message-id message-id)))
    (nnus-summary--run-refer
     "mid"
     (list :mode "mid"
           :mid mid
           :view nnus-summary-view)
     t (format "Referring %s" mid))))

;;;; Cross-article regexp search

(defun nnus-summary--reply-matches-regexp-p (res blob regexp)
  "Return non-nil when `article.get' RES and BLOB match REGEXP."
  (let ((hit nil))
    (seq-doseq (hdr (or (plist-get res :headers) []))
      (when (and (not hit)
                 (vectorp hdr)
                 (>= (length hdr) 2)
                 (or (string-match-p regexp (aref hdr 0))
                     (string-match-p regexp (aref hdr 1))))
        (setq hit t)))
    (unless hit
      (seq-doseq (part (or (plist-get res :parts) []))
        (unless hit
          (let ((kind (plist-get part :kind))
                (file (plist-get part :file))
                (slice (plist-get part :blob)))
            (unless (member kind '("image" "attachment"))
              (let ((txt
                     (cond
                      ((and (stringp file) (file-readable-p file))
                       (with-temp-buffer
                         (let ((coding-system-for-read 'utf-8-unix))
                           (insert-file-contents file))
                         (buffer-substring-no-properties
                          (point-min) (point-max))))
                      ((and (vectorp slice) (= (length slice) 2))
                       (let ((off (aref slice 0))
                             (len (aref slice 1)))
                         (if (<= (+ off len) (string-bytes blob))
                             (decode-coding-string
                              (substring blob off (+ off len))
                              'utf-8-unix)
                           "")))
                      (t ""))))
                (when (string-match-p regexp txt)
                  (setq hit t))))))))
    hit))

(defun nnus-summary--article-matches-regexp-p (aid regexp)
  "Return non-nil when article AID headers or text match REGEXP."
  (condition-case nil
      (let ((reply (nnus-ipc-call
                    "article.get"
                    (list :article_id aid
                          :headers "all"
                          :select :false
                          :fetch t))))
        (nnus-summary--reply-matches-regexp-p
         (car reply) (cdr reply) regexp))
    (nnus-ipc-rpc-error nil)))

(defun nnus-summary--finish-search-hit (found-idx regexp)
  "Jump to FOUND-IDX, display article, and recenter REGEXP match."
  (setq nnus-summary-status nil)
  (unless (nnus-summary-goto-index found-idx)
    (nnus-summary-show-index
     found-idx (/ (nnus-summary-page-height) 3)))
  (nnus-summary-select-article nil t nil nil nil t)
  (when-let* ((awin (nnus-summary-get-article-window nil)))
    (with-selected-window awin
      (goto-char (point-min))
      (when (re-search-forward regexp nil t)
        (goto-char (match-beginning 0))
        (recenter))))
  (message "Matched %s at row %d" regexp (1+ found-idx)))

(defun nnus-summary--search-step-async
    (buf seq regexp dir idx total slice-start slice-rows)
  "Continue chained async article search in BUF for REGEXP at IDX.
Walks in direction DIR across TOTAL articles using SLICE-START and
SLICE-ROWS, aborting cleanly when BUF dies or SEQ no longer matches
the buffer's active search sequence counter."
  (when (and (buffer-live-p buf)
             (eql seq (nnus-summary-s-search-seq (nnus-summary-st buf))))
    (with-current-buffer buf
      (cond
       ((or (< idx 0) (>= idx total) (null nnus-summary-view))
        (setq nnus-summary-status nil)
        (nnus-window-request-refresh buf 0.01)
        (message "No %s article matching %s"
                 (if (< dir 0) "previous" "next") regexp))
       ((not (and (>= idx slice-start)
                  (< idx (+ slice-start (length slice-rows)))))
        (let* ((before (if (< dir 0) 48 0))
               (after (if (> dir 0) 48 0))
               (params (list :view nnus-summary-view
                             :snap nnus-summary-snap
                             :prev_index idx
                             :before before
                             :after after)))
          (when nnus-summary-anchor-aid
            (setq params (plist-put params :anchor
                                    nnus-summary-anchor-aid)))
          (nnus-ipc-call-async
           "view.window" params
           (lambda (sl _blob)
             (nnus-summary--search-step-async
              buf seq regexp dir idx total
              (or (plist-get sl :start_index) 0)
              (or (plist-get sl :rows) [])))
           (lambda (_err)
             (when (and (buffer-live-p buf)
                        (eql seq (nnus-summary-s-search-seq
                                  (nnus-summary-st buf))))
               (with-current-buffer buf
                 (setq nnus-summary-status nil)
                 (nnus-window-request-refresh buf 0.01)
                 (message "Article search stopped")))))))
       (t
        (let* ((rel (- idx slice-start))
               (aid (and (>= rel 0)
                         (< rel (length slice-rows))
                         (nnus-summary-row-aid
                          (aref slice-rows rel)))))
          (if (not aid)
              (nnus-summary--search-step-async
               buf seq regexp dir (+ idx dir) total
               slice-start slice-rows)
            (setq nnus-summary-status
                  (format "searching %d/%d..." (1+ idx) total))
            (nnus-window-request-refresh buf 0.05)
            (nnus-ipc-call-async
             "article.get"
             (list :article_id aid
                   :headers "all"
                   :select :false
                   :fetch t)
             (lambda (res blob)
               (when (and (buffer-live-p buf)
                          (eql seq (nnus-summary-s-search-seq
                                    (nnus-summary-st buf))))
                 (with-current-buffer buf
                   (if (nnus-summary--reply-matches-regexp-p
                        res blob regexp)
                       (nnus-summary--finish-search-hit idx regexp)
                     (nnus-summary--search-step-async
                      buf seq regexp dir (+ idx dir) total
                      slice-start slice-rows)))))
             (lambda (_err)
               (nnus-summary--search-step-async
                buf seq regexp dir (+ idx dir) total
                slice-start slice-rows))))))))))

(defun nnus-summary-search-article-forward (regexp &optional backward)
  "Search forward across Summary articles for REGEXP and select match.
When BACKWARD is non-nil, search backward instead."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Search articles backward (regexp): "
            "Search articles forward (regexp): ")
          nil nil (nnus-summary-s-last-search-regexp (nnus-summary-st)))
         current-prefix-arg))
  (when (string-empty-p regexp)
    (user-error "Search regexp must not be empty"))
  (let ((st (nnus-summary-st)))
    (setf (nnus-summary-s-last-search-regexp st) regexp
          (nnus-summary-s-search-seq st)
          (1+ (nnus-summary-s-search-seq st)))
    (let* ((dir (if backward -1 1))
           (total nnus-summary-total)
           (cur (or (nnus-summary-index-at-point)
                    nnus-summary-anchor-index))
           (idx (+ cur dir))
           (sync-p (and (fboundp 'nnus-ipc-should-wait-p)
                        (nnus-ipc-should-wait-p t nil))))
      (if (not sync-p)
          (progn
            (nnus-summary--search-step-async
             (current-buffer) (nnus-summary-s-search-seq st) regexp
             dir idx total nnus-summary-start-index nnus-summary-rows)
            (message "Searching articles %s for %s..."
                     (if backward "backward" "forward") regexp))
        (let ((found-idx nil)
              (slice-start -1)
              (slice-rows []))
          (with-local-quit
            (while (and (>= idx 0) (< idx total) (not found-idx))
              (unless (and (>= idx slice-start)
                           (< idx (+ slice-start (length slice-rows))))
                (let* ((before (if (< dir 0) 48 0))
                       (after (if (> dir 0) 48 0))
                       (sl (nnus-summary-fetch-and-cache
                            :anchor nnus-summary-anchor-aid
                            :prev-index idx
                            :before before
                            :after after)))
                  (setq slice-start (or (plist-get sl :start_index) 0)
                        slice-rows (or (plist-get sl :rows) []))))
              (let ((rel (- idx slice-start)))
                (when (and (>= rel 0) (< rel (length slice-rows)))
                  (let ((aid (nnus-summary-row-aid
                              (aref slice-rows rel))))
                    (when (nnus-summary--article-matches-regexp-p
                           aid regexp)
                      (setq found-idx idx)))))
              (setq idx (+ idx dir))))
          (if found-idx
              (nnus-summary--finish-search-hit found-idx regexp)
            (message "No %s article matching %s"
                     (if backward "previous" "next") regexp)))))))

(defun nnus-summary-search-article-backward (regexp)
  "Search backward across Summary articles for REGEXP."
  (interactive
   (list (read-string
          "Search articles backward (regexp): "
          nil nil (nnus-summary-s-last-search-regexp (nnus-summary-st)))))
  (nnus-summary-search-article-forward regexp t))

(defun nnus-summary-repeat-search-article-forward ()
  "Repeat the previous forward article regexp search."
  (interactive)
  (let ((rx (nnus-summary-s-last-search-regexp (nnus-summary-st))))
    (unless rx
      (user-error "No previous article search"))
    (nnus-summary-search-article-forward rx nil)))

(defun nnus-summary-repeat-search-article-backward ()
  "Repeat the previous backward article regexp search."
  (interactive)
  (let ((rx (nnus-summary-s-last-search-regexp (nnus-summary-st))))
    (unless rx
      (user-error "No previous article search"))
    (nnus-summary-search-article-forward rx t)))

(provide 'nnus-summary-refer)
;;; nnus-summary-refer.el ends here
