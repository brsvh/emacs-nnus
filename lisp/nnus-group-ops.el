;;; nnus-group-ops.el --- Group listing and management commands for nnus -*- lexical-binding: t; -*-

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

;; Interactive listing, composable set operations, descriptions,
;; process marks, subscription/level management, sorting, catch-up,
;; local expiry, feed subscription, and writable folder lifecycle
;; commands for `*nnus-group*'.
;;
;; Depends one-way on `nnus-group-core' and is required by
;; `nnus-group'.

;;; Code:

(require 'cl-lib)
(require 'nnus-group-core)
(require 'nnus-ipc)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)

;;;; Composable group-set helpers

(defun nnus-group--combine-rows (op other)
  "Combine displayed group rows with OTHER using set operator OP.
OP is one of `plus' (union), `flush' (difference), or `limit'
\(intersection)."
  (let ((rows (nnus-group-rows))
        (other-ids (make-hash-table :test 'eql)))
    (dolist (row other)
      (puthash (nnus-group-row-gid row) t other-ids))
    (pcase op
      ('plus
       (let ((have (make-hash-table :test 'eql))
             (added nil))
         (dolist (row rows)
           (puthash (nnus-group-row-gid row) t have))
         (dolist (row other)
           (unless (gethash (nnus-group-row-gid row) have)
             (push row added)))
         (append rows (nreverse added))))
      ('flush
       (seq-remove (lambda (row)
                     (gethash (nnus-group-row-gid row) other-ids))
                   rows))
      ('limit
       (seq-filter (lambda (row)
                     (gethash (nnus-group-row-gid row) other-ids))
                   rows))
      (_ other))))

(defun nnus-group--subkey-query (key &optional arg)
  "Query group rows corresponding to listing subkey KEY with ARG."
  (let ((lvl (if arg
                 (prefix-numeric-value arg)
               nnus-group-default-level)))
    (pcase key
      (?!
       (nnus-group-query-rows
        '(:min_level 1 :max_level 9 :ticked_only t :with_desc t)))
      (??
       (nnus-group-query-rows
        '(:min_level 1 :max_level 9 :dormant_only t :with_desc t)))
      (?c
       (nnus-group-query-rows
        '(:min_level 1 :max_level 9 :persistent_only t :with_desc t)))
      (?l
       (let ((target (if arg
                         (prefix-numeric-value arg)
                       (read-number "List level (1-9): " 3))))
         (nnus-group-query-rows
          (list :min_level target :max_level target :with_desc t))))
      (?M
       (let ((rx (read-regexp "Match all groups (regexp): ")))
         (nnus-group-query-rows
          '(:min_level 1 :max_level 9 :with_desc t) rx)))
      (?m
       (let ((rx (read-regexp "Match unread groups (regexp): ")))
         (nnus-group-query-rows
          '(:min_level 1 :max_level 9 :unread_only t :with_desc t)
          rx)))
      (?A
       (nnus-group-query-rows
        '(:min_level 1 :max_level 8 :with_desc t)))
      (?u
       (nnus-group-query-rows
        (list :min_level 1 :max_level lvl :with_desc t)))
      (?s
       (nnus-group-query-rows
        (list :min_level 1 :max_level lvl
              :unread_only t :with_desc t)))
      (?z
       (nnus-group-query-rows
        '(:min_level 8 :max_level 8 :with_desc t)))
      (?k
       (nnus-group-query-rows
        '(:min_level 9 :max_level 9 :with_desc t)))
      (_ (user-error "Unknown group listing selector: %c" key)))))

(defun nnus-group--apply-set-op (op &optional arg)
  "Apply set combiner OP (`plus', `flush', or `limit') with ARG."
  (let* ((keys (this-command-keys-vector))
         (subkey (aref keys (1- (length keys))))
         (other (nnus-group--subkey-query subkey arg))
         (next (nnus-group--combine-rows op other)))
    (nnus-group-consume-list-meta t)
    (nnus-group-set-rows next (format "%s:%c" op subkey))))

;;;; Read-only listing commands

(defun nnus-group-list-groups (&optional level)
  "List subscribed groups with unread articles up to LEVEL."
  (interactive "P")
  (let* ((max-lvl (if level
                      (prefix-numeric-value level)
                    nnus-group-default-level))
         (params (list :min_level 1
                       :max_level max-lvl
                       :unread_only t
                       :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows
     rows (format "unread <=%d" max-lvl) (list :params params))))

(defun nnus-group-list-all-groups (&optional level)
  "List all groups with level up to LEVEL, including read groups."
  (interactive "P")
  (let* ((max-lvl (if level
                      (prefix-numeric-value level)
                    nnus-group-default-level))
         (params (list :min_level 1
                       :max_level max-lvl
                       :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows
     rows (format "all <=%d" max-lvl) (list :params params))))

(defun nnus-group-list-level (level &optional all)
  "List groups at subscription LEVEL.
With prefix argument ALL, include groups with zero unread articles."
  (interactive
   (list (read-number "List groups on level (1-9): " 3)
         current-prefix-arg))
  (let* ((params (if all
                     (list :min_level level :max_level level
                           :with_desc t)
                   (list :min_level level :max_level level
                         :unread_only t :with_desc t)))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows
     rows (format "level %d" level) (list :params params))))

(defun nnus-group-list-matching (regexp)
  "List groups with unread articles whose names match REGEXP."
  (interactive "sList unread groups matching regexp: ")
  (let* ((params '(:min_level 1 :max_level 9
                              :unread_only t :with_desc t))
         (rows (nnus-group-query-rows params regexp)))
    (nnus-group-set-rows
     rows (format "match /%s/" regexp)
     (list :params params :name-rx regexp))))

(defun nnus-group-list-all-matching (regexp)
  "List all groups whose names match REGEXP."
  (interactive "sList all groups matching regexp: ")
  (let* ((params '(:min_level 1 :max_level 9 :with_desc t))
         (rows (nnus-group-query-rows params regexp)))
    (nnus-group-set-rows
     rows (format "all /%s/" regexp)
     (list :params params :name-rx regexp))))

(defun nnus-group-apropos (regexp)
  "List all groups whose names match REGEXP."
  (interactive "sGroup apropos (regexp): ")
  (nnus-group-list-all-matching regexp))

(defun nnus-group-description-apropos (regexp)
  "List groups whose names or descriptions match REGEXP."
  (interactive "sGroup description apropos (regexp): ")
  (let* ((params '(:min_level 1 :max_level 9 :with_desc t))
         (rows (nnus-group-query-rows params nil regexp)))
    (nnus-group-set-rows
     rows (format "desc /%s/" regexp)
     (list :params params :desc-rx regexp))))

(defun nnus-group-list-zombies ()
  "List all zombie newsgroups (level 8)."
  (interactive)
  (let* ((params '(:min_level 8 :max_level 8 :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "zombies" (list :params params))))

(defun nnus-group-list-killed ()
  "List all killed newsgroups (level 9)."
  (interactive)
  (let* ((params '(:min_level 9 :max_level 9 :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "killed" (list :params params))))

(defun nnus-group-list-ticked ()
  "List all groups containing ticked articles."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :ticked_only t :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "ticked" (list :params params))))

(defun nnus-group-list-dormant ()
  "List all groups containing dormant articles."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :dormant_only t :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "dormant" (list :params params))))

;;;###autoload
(defun nnus-group-list-persistent ()
  "List all groups containing persistent (`*') articles (`A c')."
  (interactive)
  (let* ((params '(:min_level 1 :max_level 9
                              :persistent_only t :with_desc t))
         (rows (nnus-group-query-rows params)))
    (nnus-group-set-rows rows "persistent" (list :params params))
    (message "Listed %d group%s with persistent articles"
             (length rows) (if (= (length rows) 1) "" "s"))))

(defun nnus-group-list-plus (&optional arg)
  "Add groups matching the final key to the current group list.
Optional prefix ARG is forwarded to level-based selectors."
  (interactive "P")
  (nnus-group--apply-set-op 'plus arg))

(defun nnus-group-list-flush (&optional arg)
  "Remove groups matching the final key from the current group list.
Optional prefix ARG is forwarded to level-based selectors."
  (interactive "P")
  (nnus-group--apply-set-op 'flush arg))

(defun nnus-group-list-limit (&optional arg)
  "Limit the current group list to groups matching the final key.
Optional prefix ARG is forwarded to level-based selectors."
  (interactive "P")
  (nnus-group--apply-set-op 'limit arg))

;;;; Descriptions and help

(defun nnus-group-describe-group (&optional refresh)
  "Display the description of the group at point.
With prefix argument REFRESH, force a non-blocking background
`LIST NEWSGROUPS' refresh job and update when daemon events arrive."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let* ((gid (nnus-group-row-gid row))
           (name (nnus-group-row-name row))
           (res (car (nnus-ipc-call
                      "group.describe"
                      (list :groups (vector gid)
                            :refresh (if refresh t :false)))))
           (rows (plist-get res :rows))
           (jobs (plist-get res :jobs))
           (skipped (plist-get res :refresh_skipped))
           (entry (and (vectorp rows) (> (length rows) 0)
                       (aref rows 0)))
           (desc (and entry (aref entry 1)))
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
                   (frows (plist-get fresh :rows))
                   (fent (and (vectorp frows) (> (length frows) 0)
                              (aref frows 0))))
              (setq desc (and fent (aref fent 1))
                    has-jobs nil)))))
      (when (stringp desc)
        (aset row 10 desc)
        (nnus-window-request-refresh (current-buffer) 0.01))
      (cond
       (has-jobs
        (message "%s: %s (refreshing in background...)"
                 name (or desc "(fetching...)")))
       ((equal skipped "cold_auth")
        (message "%s: %s (cached; C-u to refresh)"
                 name (or desc "(no description)")))
       (t
        (message "%s: %s" name (or desc "(no description)")))))))

(defun nnus-group-describe-all-groups (&optional refresh)
  "Fetch descriptions for all groups and display them.
With prefix argument REFRESH, dispatch a non-blocking background
`LIST NEWSGROUPS' job and refresh `*nnus-group*' asynchronously."
  (interactive "P")
  (let* ((res (car (nnus-ipc-call
                    "group.describe"
                    (list :groups "all"
                          :refresh (if refresh t :false)))))
         (rows (plist-get res :rows))
         (jobs (plist-get res :jobs))
         (skipped (plist-get res :refresh_skipped))
         (updated (nnus-group-apply-description-rows rows))
         (has-jobs (and (vectorp jobs) (> (length jobs) 0))))
    (setq nnus-group-show-descriptions t)
    (when (and has-jobs
               (nnus-ipc-should-wait-p
                (and refresh t) (zerop updated)))
      (let ((wait (nnus-ipc-wait-jobs
                   jobs nil "Fetching group descriptions")))
        (when (eq (plist-get wait :status) 'done)
          (let ((fresh (car (nnus-ipc-call
                             "group.describe"
                             (list :groups "all" :refresh :false)))))
            (setq updated (nnus-group-apply-description-rows
                           (plist-get fresh :rows))
                  has-jobs nil)))))
    (when has-jobs
      (nnus-group-set-status "fetching descriptions..."))
    (when (derived-mode-p 'textui-mode)
      (nnus-window-refresh-preserving-anchor (current-buffer)))
    (cond
     (has-jobs
      (message
       "Showing %d cached descriptions (refreshing in background)"
       updated))
     ((equal skipped "cold_auth")
      (message
       "Updated %d cached descriptions (cold auth skipped; C-u M-d)"
       updated))
     (t
      (message "Updated %d group description%s"
               updated (if (= updated 1) "" "s"))))))

(defun nnus-group-describe-briefly ()
  "Display a one-line summary of common group buffer commands."
  (interactive)
  (message
   "n/p:unread N/P:group l/L:list g/M-g:sync C-c C-d:desc z:suspend q:quit"))

(defun nnus-group-version ()
  "Display the nnus version string in the echo area."
  (interactive)
  (nnus-version))

;;;; Sync and session lifecycle commands

(defun nnus-group-get-new-news (&optional level)
  "Request background overview sync for subscribed groups up to LEVEL."
  (interactive "P")
  (let* ((max-lvl (if level
                      (prefix-numeric-value level)
                    nnus-group-default-level))
         (res (car (nnus-ipc-call
                    "sync.now"
                    (list :groups "all" :level_max max-lvl))))
         (job (plist-get res :job)))
    (nnus-group-set-status (format "sync job #%d" job))
    (message "Started sync job #%d (level <= %d)" job max-lvl)))

(defun nnus-group-get-new-news-this-group (&optional n)
  "Request background overview sync for N groups starting at point."
  (interactive "p")
  (let* ((count (max 1 (or n 1)))
         (rows (nnus-group-rows))
         (idx (nnus-group-row-index (nnus-group-gid-at-point))))
    (unless idx
      (user-error "No group on current line"))
    (let* ((slice (cl-subseq rows
                             idx
                             (min (length rows) (+ idx count))))
           (gids (vconcat (mapcar #'nnus-group-row-gid slice)))
           (res (car (nnus-ipc-call "sync.now" (list :groups gids))))
           (job (plist-get res :job)))
      (nnus-group-set-status (format "sync job #%d" job))
      (message "Started sync job #%d for %d group%s"
               job (length gids) (if (= (length gids) 1) "" "s")))))

(defun nnus-group-activate-all-groups ()
  "Request background overview sync for all non-killed groups."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "sync.now"
                    '(:groups "all" :level_max 8))))
         (job (plist-get res :job)))
    (nnus-group-set-status (format "sync-all job #%d" job))
    (message "Started full sync job #%d" job)))

(defun nnus-group-save-newsrc ()
  "Confirm that group state is persisted continuously in SQLite WAL."
  (interactive)
  (message "nnus state is continuously persisted in SQLite WAL"))

(defun nnus-group-suspend ()
  "Suspend nnus without closing `*nnus-group*'."
  (interactive)
  (run-hooks 'nnus-before-exit-hook)
  (nnus-window-suspend))

(defun nnus-group-exit ()
  "Quit nnus, close all nnus buffers, and restore prior windows."
  (interactive)
  (run-hooks 'nnus-before-exit-hook)
  (nnus-window-quit))

(defun nnus-group-quit ()
  "Quit nnus immediately and restore prior windows."
  (interactive)
  (run-hooks 'nnus-before-exit-hook)
  (nnus-window-quit))

;;;; Process marks, group management, sorting, and catch-up

(defun nnus-group-mark-group (&optional n)
  "Add session process mark to N groups starting at point."
  (interactive "p")
  (let* ((tbl (nnus-group-ensure-process-marks))
         (count (or n 1))
         (step (if (< count 0) -1 1)))
    (dotimes (_ (abs count))
      (when-let* ((gid (nnus-group-gid-at-point)))
        (puthash gid t tbl)
        (nnus-group-move-matching step #'identity)))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))))

(defun nnus-group-unmark-group (&optional n)
  "Remove session process mark from N groups starting at point."
  (interactive "p")
  (let* ((tbl (nnus-group-ensure-process-marks))
         (count (or n 1))
         (step (if (< count 0) -1 1)))
    (dotimes (_ (abs count))
      (when-let* ((gid (nnus-group-gid-at-point)))
        (remhash gid tbl)
        (nnus-group-move-matching step #'identity)))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))))

(defun nnus-group-unmark-all-groups ()
  "Clear all session process marks in `*nnus-group*'."
  (interactive)
  (nnus-group-clear-process-marks)
  (when (derived-mode-p 'textui-mode)
    (textui-refresh (current-buffer)))
  (message "Cleared all group process marks"))

(defun nnus-group-mark-buffer ()
  "Process-mark all currently displayed groups in `*nnus-group*'."
  (interactive)
  (let ((tbl (nnus-group-ensure-process-marks))
        (rows (nnus-group-rows)))
    (dolist (row rows)
      (puthash (nnus-group-row-gid row) t tbl))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Marked %d group%s"
             (length rows) (if (= (length rows) 1) "" "s"))))

(defun nnus-group-mark-regexp (regexp)
  "Process-mark all displayed groups whose names match REGEXP."
  (interactive "sMark groups matching regexp: ")
  (let ((tbl (nnus-group-ensure-process-marks))
        (count 0))
    (dolist (row (nnus-group-rows))
      (when (string-match-p regexp (nnus-group-row-name row))
        (puthash (nnus-group-row-gid row) t tbl)
        (setq count (1+ count))))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Marked %d matching group%s"
             count (if (= count 1) "" "s"))))

(defun nnus-group-mark-region (beg end)
  "Process-mark all displayed groups in the region BEG..END."
  (interactive "r")
  (let ((tbl (nnus-group-ensure-process-marks))
        (gids (nnus-group-rows-in-region beg end nil)))
    (dolist (gid gids)
      (puthash gid t tbl))
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Marked %d group%s in region"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-group-universal-argument (&optional arg)
  "Execute the next key command on all process/prefix target groups.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (keys (read-key-sequence-vector "Execute on marked groups: "))
         (cmd (keymap-lookup nil (key-description keys) t)))
    (unless (commandp cmd)
      (user-error "%s is undefined" (key-description keys)))
    (nnus-group-clear-process-marks gids)
    (dolist (gid gids)
      (when (nnus-group-goto-gid gid)
        (let ((current-prefix-arg nil))
          (call-interactively cmd))))))

(defun nnus-group-toggle-subscription-at-point (&optional arg)
  "Toggle subscription (levels 3 and 6) on process/prefix groups.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "group.level"
                    (list :targets (vconcat gids) :toggle t))))
         (rows (plist-get res :rows)))
    (nnus-group-clear-process-marks gids)
    (nnus-group-apply-level-updates rows)
    (message "Toggled subscription for %d group%s"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-group-toggle-subscription (group)
  "Prompt for GROUP and toggle its subscription level."
  (interactive
   (let* ((all (nnus-group-query-rows
                '(:min_level 1 :max_level 9 :with_desc t)))
          (names (mapcar #'nnus-group-row-name all)))
     (list (completing-read "Toggle subscription for group: "
                            names nil t))))
  (let* ((all (nnus-group-query-rows
               '(:min_level 1 :max_level 9 :with_desc t)))
         (row (seq-find (lambda (r)
                          (equal (nnus-group-row-name r) group))
                        all)))
    (unless row
      (user-error "No such group: %s" group))
    (let* ((gid (nnus-group-row-gid row))
           (res (car (nnus-ipc-call
                      "group.level"
                      (list :targets (vector gid) :toggle t))))
           (pairs (plist-get res :rows))
           (new-lv (and (vectorp pairs) (> (length pairs) 0)
                        (aref (aref pairs 0) 1))))
      (when new-lv
        (aset row 1 new-lv))
      (if (nnus-group-row-by-gid gid)
          (nnus-group-apply-level-updates pairs)
        (nnus-group-set-rows
         (append (nnus-group-rows) (list row)) nil nil gid))
      (message "%s is now at level %s" group (or new-lv "?")))))

(defun nnus-group-set-current-level (level &optional arg)
  "Set subscription LEVEL (1-9) on process/prefix target groups.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive
   (list (read-number "New group level (1-9): " 3)
         current-prefix-arg))
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "group.level"
                    (list :targets (vconcat gids) :level level))))
         (rows (plist-get res :rows)))
    (nnus-group-clear-process-marks gids)
    (nnus-group-apply-level-updates rows)
    (message "Set level %d on %d group%s"
             level (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-group-kill-group (&optional arg)
  "Kill process/prefix target groups (level 9) onto daemon kill ring.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "group.kill"
                    (list :targets (vconcat gids)))))
         (killed (plist-get res :killed)))
    (nnus-group-remove-killed-rows killed)
    (message "Killed %d group%s"
             (length killed) (if (= (length killed) 1) "" "s"))))

(defun nnus-group-kill-region (beg end)
  "Kill groups in region BEG..END, excluding the group at point."
  (interactive "r")
  (let ((gids (nnus-group-rows-in-region beg end t)))
    (unless gids
      (user-error "No groups in region to kill"))
    (let* ((res (car (nnus-ipc-call
                      "group.kill"
                      (list :targets (vconcat gids)))))
           (killed (plist-get res :killed)))
      (nnus-group-remove-killed-rows killed)
      (message "Killed %d group%s in region"
               (length killed) (if (= (length killed) 1) "" "s")))))

(defun nnus-group-kill-all-zombies ()
  "Kill all zombie groups (level 8) onto the daemon kill ring."
  (interactive)
  (let* ((res (car (nnus-ipc-call "group.kill" '(:level 8))))
         (killed (plist-get res :killed)))
    (nnus-group-remove-killed-rows killed)
    (message "Killed %d zombie group%s"
             (length killed) (if (= (length killed) 1) "" "s"))))

(defun nnus-group-kill-level (level)
  "Kill all groups currently at subscription LEVEL."
  (interactive "nKill all groups on level (1-9): ")
  (let* ((res (car (nnus-ipc-call
                    "group.kill" (list :level level))))
         (killed (plist-get res :killed)))
    (nnus-group-remove-killed-rows killed)
    (message "Killed %d group%s on level %d"
             (length killed) (if (= (length killed) 1) "" "s")
             level)))

(defun nnus-group-yank-group (&optional count)
  "Yank COUNT most recently killed groups before the current group."
  (interactive "p")
  (let* ((n (max 1 (or count 1)))
         (before (nnus-group-gid-at-point))
         (params (if before
                     (list :before before :count n)
                   (list :count n)))
         (res (car (nnus-ipc-call "group.yank" params)))
         (yanked (plist-get res :rows)))
    (if (or (null yanked) (= (length yanked) 0))
        (message "Group kill ring is empty")
      (let* ((all (nnus-group-query-rows
                   '(:min_level 1 :max_level 9 :with_desc t)))
             (by-id (nnus-group-index-rows all))
             (yank-ids (make-hash-table :test 'eql))
             (restored nil))
        (dotimes (i (length yanked))
          (let ((gid (aref (aref yanked i) 0)))
            (puthash gid t yank-ids)
            (when-let* ((row (gethash gid by-id)))
              (push row restored))))
        (setq restored (nreverse restored))
        (let* ((base (seq-remove
                      (lambda (r)
                        (gethash (nnus-group-row-gid r) yank-ids))
                      (nnus-group-rows)))
               (pos (if before
                        (or (cl-position before base
                                         :key #'nnus-group-row-gid
                                         :test #'eql)
                            (length base))
                      (length base)))
               (merged (append (cl-subseq base 0 pos)
                               restored
                               (cl-subseq base pos)))
               (focus (and restored
                           (nnus-group-row-gid (car restored)))))
          (nnus-group-set-rows merged nil nil focus)
          (message "Yanked %d group%s"
                   (length restored)
                   (if (= (length restored) 1) "" "s")))))))

(defun nnus-group-transpose-groups (&optional n)
  "Move the current group up N places (down if N is negative)."
  (interactive "p")
  (let ((gid (nnus-group-gid-at-point))
        (delta (- (or n 1))))
    (unless gid
      (user-error "No group on current line"))
    (let* ((res (car (nnus-ipc-call
                      "group.move"
                      (list :group_id gid :delta delta))))
           (order (plist-get res :rows)))
      (nnus-group-apply-order order gid))))

(defun nnus-group--sort-by (by reverse &optional selected-only arg)
  "Sort groups by key BY (symbol or string), reversing when REVERSE.
When SELECTED-ONLY is non-nil, restrict sorting to process/prefix
target groups resolved with ARG."
  (let* ((key (if (symbolp by) (symbol-name by) by))
         (targets (when selected-only
                    (nnus-group-work-groups arg)))
         (params (if targets
                     (list :by key
                           :reverse (if reverse t :false)
                           :targets (vconcat targets))
                   (list :by key
                         :reverse (if reverse t :false))))
         (res (car (nnus-ipc-call "group.sort" params)))
         (order (plist-get res :rows)))
    (when targets
      (nnus-group-clear-process-marks targets))
    (nnus-group-apply-order order)
    (message "Sorted %s by %s%s"
             (if targets
                 (format "%d selected groups" (length targets))
               "groups")
             key (if reverse " (reversed)" ""))))

(defun nnus-group-sort-groups (&optional reverse)
  "Sort all groups using `nnus-group-default-sort'.
With prefix argument REVERSE, invert the sort order."
  (interactive "P")
  (nnus-group--sort-by nnus-group-default-sort reverse nil))

(defun nnus-group-sort-groups-by-alphabet (&optional reverse)
  "Sort all groups alphabetically by name (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "alphabet" reverse nil))

(defun nnus-group-sort-groups-by-real-name (&optional reverse)
  "Sort all groups by unprefixed real name (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "real-name" reverse nil))

(defun nnus-group-sort-groups-by-unread (&optional reverse)
  "Sort all groups by unread count (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "unread" reverse nil))

(defun nnus-group-sort-groups-by-level (&optional reverse)
  "Sort all groups by subscription level (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "level" reverse nil))

(defun nnus-group-sort-groups-by-method (&optional reverse)
  "Sort all groups by server/method name (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "method" reverse nil))

(defun nnus-group-sort-groups-by-rank (&optional reverse)
  "Sort all groups by rank (REVERSE with prefix)."
  (interactive "P")
  (nnus-group--sort-by "rank" reverse nil))

(defun nnus-group-sort-selected-groups (&optional arg)
  "Sort process/prefix target groups using `nnus-group-default-sort'.
Optional prefix ARG selects target groups or reverses when raw."
  (interactive "P")
  (nnus-group--sort-by nnus-group-default-sort nil t arg))

(defun nnus-group-sort-selected-groups-by-alphabet (&optional arg)
  "Sort process/prefix target groups alphabetically with ARG."
  (interactive "P")
  (nnus-group--sort-by "alphabet" nil t arg))

(defun nnus-group-sort-selected-groups-by-real-name (&optional arg)
  "Sort process/prefix target groups by real name with ARG."
  (interactive "P")
  (nnus-group--sort-by "real-name" nil t arg))

(defun nnus-group-sort-selected-groups-by-unread (&optional arg)
  "Sort process/prefix target groups by unread count with ARG."
  (interactive "P")
  (nnus-group--sort-by "unread" nil t arg))

(defun nnus-group-sort-selected-groups-by-level (&optional arg)
  "Sort process/prefix target groups by level with ARG."
  (interactive "P")
  (nnus-group--sort-by "level" nil t arg))

(defun nnus-group-sort-selected-groups-by-method (&optional arg)
  "Sort process/prefix target groups by server/method with ARG."
  (interactive "P")
  (nnus-group--sort-by "method" nil t arg))

(defun nnus-group-sort-selected-groups-by-rank (&optional arg)
  "Sort process/prefix target groups by rank with ARG."
  (interactive "P")
  (nnus-group--sort-by "rank" nil t arg))

(defun nnus-group-catchup-current (&optional arg)
  "Mark all unread articles in target groups read, preserving ticks.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (n (nnus-group-run-catchup gids nil nil)))
    (message "Caught up %d group%s" n (if (= n 1) "" "s"))))

(defun nnus-group-catchup-current-all (&optional arg)
  "Mark all articles including ticked and dormant read in targets.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (n (nnus-group-run-catchup gids t nil)))
    (message "Caught up all articles in %d group%s"
             n (if (= n 1) "" "s"))))

(defun nnus-group-clear-data (&optional arg)
  "Clear all user marks and read ranges in process/prefix groups.
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let ((gids (nnus-group-work-groups arg)))
    (when (or (not nnus-group-confirm-clear-data)
              (not (called-interactively-p 'interactive))
              (y-or-n-p
               (format "Clear all marks and read data for %d group%s? "
                       (length gids)
                       (if (= (length gids) 1) "" "s"))))
      (let ((n (nnus-group-run-catchup gids nil t)))
        (message "Cleared marks in %d group%s"
                 n (if (= n 1) "" "s"))))))

;;;; Local expiry and feed/folder lifecycle commands

;;;###autoload
(defun nnus-group-expire-articles (&optional arg)
  "Run local cache expiry and compaction on process/prefix groups.
Optional prefix ARG selects target groups via process/prefix rules.
Submits an asynchronous background `expire.run' job in `nnusd' and
returns immediately without blocking Emacs."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "expire.run"
                    (list :groups (vconcat gids)
                          :now :false
                          :compact t
                          :sync :false))))
         (job (plist-get res :job)))
    (nnus-group-clear-process-marks gids)
    (when job
      (nnus-group-set-status (format "expire job #%d" job)))
    (message "Started local expiry for %d group%s%s"
             (length gids)
             (if (= (length gids) 1) "" "s")
             (if job (format " (job #%d)" job) ""))
    res))

;;;###autoload
(defun nnus-group-expire-all-groups ()
  "Run local cache expiry and compaction across all groups.
Submits an asynchronous background `expire.run' job in `nnusd' and
returns immediately without blocking Emacs."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "expire.run"
                    '(:groups "all" :now :false
                              :compact t :sync :false))))
         (job (plist-get res :job)))
    (when job
      (nnus-group-set-status (format "expire-all job #%d" job)))
    (message "Started local expiry for all groups%s"
             (if job (format " (job #%d)" job) ""))
    res))

(defun nnus-group--rpc-error-cb (buf status-prefix msg-prefix)
  "Return an async RPC error callback updating BUF status and echo area.
STATUS-PREFIX prefixes the `*nnus-group*' header badge and MSG-PREFIX
prefixes the echo-area error message."
  (lambda (err)
    (let ((msg (or (and (listp err) (plist-get err :msg))
                   (format "%s" err))))
      (when (buffer-live-p buf)
        (with-current-buffer buf
          (nnus-group-set-status (format "%s: %s" status-prefix msg))))
      (message "%s: %s" msg-prefix msg))))

(defun nnus-group--writable-server-names ()
  "Return candidate writable server names from `nnusd', or `(\"local\")'."
  (let* ((res (ignore-errors (car (nnus-ipc-call "server.list"))))
         (rows (plist-get res :rows))
         (names nil))
    (when (vectorp rows)
      (dotimes (i (length rows))
        (let* ((r (aref rows i))
               (kind (aref r 1))
               (name (aref r 2)))
          (when (member kind '("local" "maildir" "imap"))
            (push name names)))))
    (or (nreverse names) '("local"))))

;;;###autoload
(defun nnus-group-make-rss-group (url &optional name)
  "Subscribe to an RSS, Atom, or JSON Feed group at URL (`G R').
URL may be an `https://' or `http://' feed or website address (with
HTML `<link rel=\"alternate\">' auto-discovery), or an explicit local
`file://' path.  By default, the feed's discovered `<title>' becomes
the group name; with prefix argument (`C-u G R'), also prompt for an
explicit group NAME.  Dispatches `feed.add' asynchronously without
blocking Emacs and refreshes `*nnus-group*' as discovery and polling
complete."
  (interactive
   (let* ((raw-url (read-string "Feed URL or path: "))
          (raw-name (when current-prefix-arg
                      (read-string
                       "Feed group name (empty for feed title): "))))
     (list raw-url raw-name)))
  (let ((trimmed-url (string-trim (or url "")))
        (trimmed-name (string-trim (or name ""))))
    (when (string-empty-p trimmed-url)
      (user-error "Feed URL must not be empty"))
    (nnus-ipc-ensure-connection)
    (let* ((buf (current-buffer))
           (params (append
                    (list :url trimmed-url :sync :false)
                    (unless (string-empty-p trimmed-name)
                      (list :name trimmed-name)))))
      (nnus-group-set-status "adding feed...")
      (nnus-ipc-call-async
       "feed.add"
       params
       (lambda (res _blob)
         (let ((gid (plist-get res :group_id))
               (gname (or (plist-get res :name) trimmed-url))
               (job (plist-get res :job)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (when job
                 (nnus-group-set-status
                  (format "feed-poll job #%d" job)))
               (nnus-group-reload-async buf gid)))
           (message "Subscribed to feed `%s'%s"
                    gname
                    (if job
                        (format " (polling job #%d)" job)
                      ""))))
       (nnus-group--rpc-error-cb
        buf "feed failed" "Feed subscription failed")))))

;;;###autoload
(defun nnus-group-make-group (name &optional server level)
  "Create a writable group or folder NAME on SERVER (`G m').
SERVER defaults to `\"local\"' (or any configured writable Maildir or
IMAP server).  With prefix argument (`C-u G m'), also prompt for
subscription LEVEL (1..9, default 3).  Dispatches `group.create'
asynchronously without blocking Emacs and refreshes `*nnus-group*'."
  (interactive
   (let* ((raw-name (read-string "Group name: "))
          (servers (nnus-group--writable-server-names))
          (srv (completing-read
                (format "Server (default %s): " (car servers))
                servers nil nil nil nil (car servers)))
          (lvl (when current-prefix-arg
                 (read-number "Subscription level (1-9): " 3))))
     (list raw-name srv lvl)))
  (let ((gname (string-trim (or name "")))
        (sname (string-trim (or server "local"))))
    (when (string-empty-p gname)
      (user-error "Group name must not be empty"))
    (when (string-empty-p sname)
      (setq sname "local"))
    (nnus-ipc-ensure-connection)
    (let* ((buf (current-buffer))
           (params (append
                    (list :server sname :name gname)
                    (when (integerp level)
                      (list :level level)))))
      (nnus-group-set-status (format "creating %s..." gname))
      (nnus-ipc-call-async
       "group.create"
       params
       (lambda (res _blob)
         (let ((gid (plist-get res :group_id))
               (created-name (or (plist-get res :name) gname))
               (created-srv (or (plist-get res :server) sname)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (nnus-group-set-status nil)
               (nnus-group-reload-async buf gid)))
           (message "Created group `%s' on %s"
                    created-name created-srv)))
       (nnus-group--rpc-error-cb
        buf "create failed" "Create group failed")))))

;;;###autoload
(defun nnus-group-rename-group (new-name &optional gid)
  "Rename the writable group at point (or GID) to NEW-NAME (`G r').
Read-only NNTP, Feed, and built-in system groups are rejected by
`nnusd'.  Dispatches `group.rename' asynchronously without blocking
Emacs and refreshes `*nnus-group*' on completion."
  (interactive
   (let ((row (nnus-group-row-at-point)))
     (unless row
       (user-error "No group on current line"))
     (let ((old (nnus-group-row-name row)))
       (list (read-string (format "Rename %s to: " old) old)
             (nnus-group-row-gid row)))))
  (let* ((row (if gid
                  (nnus-group-row-by-gid gid)
                (nnus-group-row-at-point)))
         (target-gid (or gid (and row (nnus-group-row-gid row))))
         (trimmed (string-trim (or new-name ""))))
    (unless target-gid
      (user-error "No group on current line"))
    (when (string-empty-p trimmed)
      (user-error "New group name must not be empty"))
    (nnus-ipc-ensure-connection)
    (let ((buf (current-buffer)))
      (nnus-group-set-status (format "renaming to %s..." trimmed))
      (nnus-ipc-call-async
       "group.rename"
       (list :group_id target-gid :new_name trimmed)
       (lambda (res _blob)
         (let ((old (or (plist-get res :old_name) ""))
               (now (or (plist-get res :name) trimmed)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (nnus-group-set-status nil)
               (nnus-group-reload-async buf target-gid)))
           (message "Renamed group `%s' to `%s'" old now)))
       (nnus-group--rpc-error-cb
        buf "rename failed" "Rename group failed")))))

;;;###autoload
(defun nnus-group-delete-group (&optional force)
  "Delete the writable group or folder at point (`G DEL', `G <delete>').
With prefix argument FORCE, also delete non-empty folders and all
their articles.  Prompts for double confirmation interactively;
read-only NNTP, Feed, and built-in system groups are always rejected.
Dispatches `group.delete' asynchronously without blocking Emacs."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let* ((gid (nnus-group-row-gid row))
           (name (nnus-group-row-name row))
           (force-p (and force t))
           (buf (current-buffer)))
      (when (or (not (called-interactively-p 'interactive))
                (and (yes-or-no-p
                      (format
                       "Delete group `%s'%s? "
                       name
                       (if force-p " and ALL its articles" "")))
                     (yes-or-no-p
                      (format
                       "Really permanently delete `%s'? " name))))
        (nnus-ipc-ensure-connection)
        (nnus-group-set-status (format "deleting %s..." name))
        (nnus-ipc-call-async
         "group.delete"
         (list :group_id gid :force (if force-p t :false))
         (lambda (_res _blob)
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (nnus-group-set-status nil)
               (nnus-group-reload-async buf)))
           (message "Deleted group `%s'" name))
         (nnus-group--rpc-error-cb
          buf "delete failed" "Delete group failed"))))))

;;;###autoload
(defun nnus-group-expunge-group ()
  "Expunge deleted messages in the writable group at point (`G x').
On Maildir groups this unlinks trashed (`:2,...T') files; on IMAP
groups it submits an asynchronous background `EXPUNGE' job without
blocking Emacs."
  (interactive)
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (let ((gid (nnus-group-row-gid row))
          (name (nnus-group-row-name row))
          (buf (current-buffer)))
      (nnus-ipc-ensure-connection)
      (nnus-group-set-status (format "expunging %s..." name))
      (nnus-ipc-call-async
       "group.expunge"
       (list :group_id gid :sync :false)
       (lambda (res _blob)
         (let ((job (plist-get res :job))
               (expunged (or (plist-get res :expunged) 0)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (if job
                   (nnus-group-set-status
                    (format "expunge job #%d" job))
                 (nnus-group-set-status nil)
                 (nnus-group-reload-async buf gid))))
           (if job
               (message "Expunging `%s' in background (job #%d)..."
                        name job)
             (message "Expunged %d article%s in `%s'"
                      expunged (if (= expunged 1) "" "s") name))))
       (nnus-group--rpc-error-cb
        buf "expunge failed" "Expunge failed")))))

(provide 'nnus-group-ops)
;;; nnus-group-ops.el ends here
