;;; nnus-agent.el --- Declarative Agent and Category buffer for nnus -*- lexical-binding: t; -*-

;; Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

;; This file is not part of GNU Emacs.

;; This file is free software: you can redistribute it and/or modify it
;; under the terms of the GNU General Public License as published by
;; the Free Software Foundation, either version 3 of the License, or
;; (at your option) any later version.

;; This file is distributed in the hope that it will be useful, but
;; WITHOUT ANY WARRANTY; without even the implied warranty of
;; MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the GNU
;; General Public License for more details.

;; You should have received a copy of the GNU General Public License
;; along with this file.  If not, see <https://www.gnu.org/licenses/>.

;;; Commentary:

;; Declarative Agent commands across `*nnus-group*', `*nnus-server*',
;; and `*nnus-summary*' backed by `[agent]' in `config.toml' and the
;; daemon `agent.policy' / `agent.fetch' RPCs.
;;
;; The interactive `*nnus-category*' major mode lives in the companion
;; module `nnus-category.el', which depends one-way on `nnus-agent'.

;;; Code:

(require 'cl-lib)
(require 'nnus-group-core)
(require 'nnus-ipc)
(require 'nnus-server)
(require 'nnus-summary-core)
(require 'nnus-summary-marks)
(require 'nnus-summary-viewport)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)

;;;; Constants, hooks, and shared Agent state

(defvar nnus-agent-state-changed-hook
  (list #'nnus-agent-refresh-open-buffers)
  "Hook run after Agent plugged or server-offline state changes.")

(defvar nnus-agent--covered-servers nil
  "List of server names currently enrolled under Agent coverage.")

(defun nnus-agent-covered-servers ()
  "Return the list of servers currently enrolled under Agent coverage."
  nnus-agent--covered-servers)

(defun nnus-agent-refresh-open-buffers ()
  "Request coalesced refreshes on open nnus buffers displaying status."
  (dolist (name '("*nnus-group*" "*nnus-server*"
                  "*nnus-summary*" "*nnus-category*"))
    (when-let* ((buf (get-buffer name)))
      (when (buffer-live-p buf)
        (with-current-buffer buf
          (nnus-window-request-refresh buf))))))

(defun nnus-agent-apply-policy-result (res)
  "Sync cached plugged state and covered servers from policy RES."
  (when res
    (when (plist-member res :plugged)
      (let ((plugged (plist-get res :plugged)))
        (setq nnus-plugged
              (not (or (null plugged) (eq plugged :false))))))
    (when (plist-member res :covered_servers)
      (let ((covered (plist-get res :covered_servers)))
        (setq nnus-agent--covered-servers
              (if (vectorp covered) (append covered nil) covered)))))
  res)

(defun nnus-agent-sync-state ()
  "Query daemon `agent.policy' to refresh `nnus-plugged' and servers."
  (when (nnus-ipc-connected-p)
    (condition-case nil
        (nnus-agent-apply-policy-result
         (car (nnus-ipc-call "agent.policy" '(:op "list"))))
      (error nil))))

;;;###autoload
(defun nnus-agent-toggle-plugged (&optional arg)
  "Toggle whether nnus is plugged (online) or unplugged (offline).
With numeric prefix ARG, plug when positive and unplug otherwise."
  (interactive "P")
  (let* ((target (if arg
                     (if (> (prefix-numeric-value arg) 0) t :false)
                   (if nnus-plugged :false t)))
         (res (nnus-agent-apply-policy-result
               (car (nnus-ipc-call
                     "agent.policy"
                     (list :op "set-plugged" :plugged target))))))
    (run-hooks 'nnus-agent-state-changed-hook)
    (message "nnus is now %s" (if nnus-plugged "plugged" "unplugged"))
    res))

;;;; Group Agent commands (`J *' in `*nnus-group*')

;;;###autoload
(defun nnus-agent-toggle-group-plugged ()
  "Toggle offline status of the server owning the group at point."
  (interactive)
  (let ((gid (nnus-group-gid-at-point)))
    (unless gid
      (user-error "No group on current line"))
    (let* ((res (nnus-agent-apply-policy-result
                 (car (nnus-ipc-call
                       "agent.policy"
                       (list :op "set-server-offline"
                             :group_ids (vector gid))))))
           (st (or (plist-get res :server_state) "closed")))
      (run-hooks 'nnus-agent-state-changed-hook)
      (message "Server for group is now %s" st)
      res)))

;;;###autoload
(defun nnus-agent-add-group (category &optional arg)
  "Assign process/prefix target groups to Agent CATEGORY (`J a').
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive
   (let* ((res (nnus-agent-apply-policy-result
                (car (nnus-ipc-call "agent.policy" '(:op "list")))))
          (cats (plist-get res :categories))
          (names (cl-loop for c across (or cats [])
                          for n = (plist-get c :name)
                          when (and (stringp n)
                                    (not (equal n "default")))
                          collect n)))
     (list (completing-read "Agent category: " names nil nil)
           current-prefix-arg)))
  (let* ((cat (string-trim category))
         (gids (nnus-group-work-groups arg)))
    (when (string-empty-p cat)
      (user-error "Category name cannot be empty"))
    (let ((res (nnus-agent-apply-policy-result
                (car (nnus-ipc-call
                      "agent.policy"
                      (list :op "group-assign"
                            :category cat
                            :group_ids (vconcat gids)))))))
      (nnus-group-clear-process-marks gids)
      (when (derived-mode-p 'textui-mode)
        (textui-refresh (current-buffer)))
      (message "Assigned %d group%s to category %s"
               (length gids)
               (if (= (length gids) 1) "" "s")
               cat)
      res)))

;;;###autoload
(defun nnus-agent-remove-group (&optional arg)
  "Remove process/prefix target groups from their Agent category (`J r').
Optional prefix ARG selects target groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (nnus-agent-apply-policy-result
               (car (nnus-ipc-call
                     "agent.policy"
                     (list :op "group-unassign"
                           :group_ids (vconcat gids)))))))
    (nnus-group-clear-process-marks gids)
    (when (derived-mode-p 'textui-mode)
      (textui-refresh (current-buffer)))
    (message "Returned %d group%s to default Agent category"
             (length gids) (if (= (length gids) 1) "" "s"))
    res))

;;;###autoload
(defun nnus-agent-fetch-session ()
  "Fetch policy-eligible and downloadable bodies across all groups.
Starts an asynchronous background `agent.fetch' job in `nnusd' and
returns immediately without blocking Emacs."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "agent.fetch"
                    '(:session t :sync :false))))
         (job (plist-get res :job))
         (planned (or (plist-get res :planned) 0)))
    (if (= planned 0)
        (message "Agent fetch: no eligible unfetched articles")
      (when job
        (nnus-group-set-status
         (format "agent-fetch #%d (%d)" job planned)))
      (message "Started Agent session fetch for %d article%s%s"
               planned (if (= planned 1) "" "s")
               (if job (format " (job #%d)" job) "")))
    res))

;;;###autoload
(defun nnus-agent-fetch-groups (&optional arg)
  "Fetch policy-eligible bodies for process/prefix target groups (`J u').
Optional prefix ARG selects target groups via process/prefix rules.
Starts an asynchronous background `agent.fetch' job in `nnusd' and
returns immediately without blocking Emacs."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (res (car (nnus-ipc-call
                    "agent.fetch"
                    (list :group_ids (vconcat gids) :sync :false))))
         (job (plist-get res :job))
         (planned (or (plist-get res :planned) 0)))
    (nnus-group-clear-process-marks gids)
    (if (= planned 0)
        (message "Agent fetch: no eligible unfetched articles")
      (when job
        (nnus-group-set-status
         (format "agent-fetch #%d (%d)" job planned)))
      (message "Started Agent fetch for %d article%s across %d group%s%s"
               planned (if (= planned 1) "" "s")
               (length gids) (if (= (length gids) 1) "" "s")
               (if job (format " (job #%d)" job) "")))
    res))

;;;###autoload
(defun nnus-agent-synchronize-flags ()
  "Synchronize pending offline flags with remote servers (`J Y')."
  (interactive)
  (let* ((res (nnus-agent-apply-policy-result
               (car (nnus-ipc-call
                     "agent.policy"
                     '(:op "sync-flags")))))
         (synced (or (plist-get res :synced_flags) 0)))
    (message "Synchronized %d offline flag%s"
             synced (if (= synced 1) "" "s"))
    res))

;;;; Server Agent commands (`J a' / `J r' in `*nnus-server*')

;;;###autoload
(defun nnus-agent-add-server ()
  "Enroll the server at point in declarative Agent coverage."
  (interactive)
  (let* ((info (nnus-server-current-info))
         (sid (car info))
         (name (cdr info))
         (res (car (nnus-ipc-call
                    "agent.policy"
                    (list :op "server-enroll" :server_id sid)))))
    (nnus-agent-apply-policy-result res)
    (nnus-window-refresh-preserving-anchor (current-buffer))
    (message "Enrolled server %s in Agent" name)))

;;;###autoload
(defun nnus-agent-remove-server ()
  "Remove the server at point from declarative Agent coverage."
  (interactive)
  (let* ((info (nnus-server-current-info))
         (sid (car info))
         (name (cdr info))
         (res (car (nnus-ipc-call
                    "agent.policy"
                    (list :op "server-remove" :server_id sid)))))
    (nnus-agent-apply-policy-result res)
    (nnus-window-refresh-preserving-anchor (current-buffer))
    (message "Removed server %s from Agent" name)))

;;;; Summary Agent commands (`@', `J *' in `*nnus-summary*')

;;;###autoload
(defun nnus-agent-mark-article (&optional n)
  "Mark the next N articles as downloadable (`%') (`J #')."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "downloadable" nil))

;;;###autoload
(defun nnus-agent-unmark-article (&optional n)
  "Remove the downloadable (`%') mark from the next N articles (`J M-#')."
  (interactive "p")
  (nnus-summary-mark-forward (or n 1) "undownloadable" nil))

;;;###autoload
(defun nnus-agent-toggle-mark (&optional n)
  "Toggle the downloadable (`%') mark on the next N articles (`@')."
  (interactive "p")
  (unless (nnus-summary-current-view)
    (user-error "No active summary view"))
  (let* ((count (or n 1))
         (dir (if (< count 0) -1 1)))
    (dotimes (_ (abs count))
      (let ((aid (nnus-summary-aid-at-point))
            (mf (nnus-summary-current-mflags)))
        (unless (and aid mf)
          (user-error "No article on current line"))
        (let* ((is-dl (/= (logand mf nnus-mflag-downloadable) 0))
               (op (if is-dl "undownloadable" "downloadable")))
          (nnus-summary-apply-marks op (list :current aid))
          (nnus-summary-next-line dir))))))

;;;###autoload
(defun nnus-agent-catchup ()
  "Mark all unhandled unread articles in this group as read (`J c').
Spares persistent, fetched, downloadable, ticked, and dormant articles."
  (interactive)
  (let* ((res (nnus-summary-apply-marks "read" nil "unhandled"))
         (cnt (length (or (plist-get res :resolved) []))))
    (message "Marked %d unhandled article%s as read"
             cnt (if (= cnt 1) "" "s"))
    cnt))

(defun nnus-agent--dispatch-summary-fetch (params label)
  "Dispatch non-blocking `agent.fetch' with PARAMS and status LABEL."
  (let* ((res (car (nnus-ipc-call "agent.fetch" params)))
         (job (plist-get res :job))
         (planned (or (plist-get res :planned) 0)))
    (if (= planned 0)
        (message "Agent fetch (%s): no unfetched articles" label)
      (when job
        (nnus-summary-set-job-status
         job (format "agent-fetch #%d (%d)" job planned)))
      (message "Started Agent fetch (%s) for %d article%s%s"
               label planned (if (= planned 1) "" "s")
               (if job (format " (job #%d)" job) "")))
    res))

;;;###autoload
(defun nnus-agent-summary-fetch-series (&optional arg)
  "Fetch process-marked (or prefix ARG) articles into local cache (`J s')."
  (interactive "P")
  (let ((view (nnus-summary-current-view)))
    (unless view
      (user-error "No active summary view"))
    (let ((targets (nnus-summary-work-targets arg)))
      (nnus-agent--dispatch-summary-fetch
       (list :view view :targets targets :sync :false)
       "series"))))

;;;###autoload
(defun nnus-agent-summary-fetch-group ()
  "Fetch all downloadable (`%') articles in this group (`J u')."
  (interactive)
  (let ((view (nnus-summary-current-view)))
    (unless view
      (user-error "No active summary view"))
    (nnus-agent--dispatch-summary-fetch
     (list :view view :downloadable_only t :sync :false)
     "downloadable")))

;;;###autoload
(defun nnus-agent-fetch-group (&optional all)
  "Fetch policy-eligible unfetched articles in this group (`J S').
With prefix argument ALL, fetch all unfetched articles in the view."
  (interactive "P")
  (let ((view (nnus-summary-current-view)))
    (unless view
      (user-error "No active summary view"))
    (nnus-agent--dispatch-summary-fetch
     (list :view view
           :all (if all t :false)
           :sync :false)
     (if all "all" "policy"))))

(provide 'nnus-agent)
;;; nnus-agent.el ends here
