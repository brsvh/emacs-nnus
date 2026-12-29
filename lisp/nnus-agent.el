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
;; and `*nnus-summary*', together with the `*nnus-category*' policy
;; buffer (`nnus-category-mode') backed by `[agent]' in `config.toml'
;; and the daemon `agent.policy' / `agent.fetch' RPCs.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

;;;; Constants, hooks, and shared Agent state

(defconst nnus-category-buffer-name "*nnus-category*"
  "Name of the nnus declarative Agent category buffer.")

(defvar nnus-agent-state-changed-hook
  (list #'nnus-agent-refresh-open-buffers)
  "Hook run after Agent plugged or server-offline state changes.")

(defvar nnus-agent--covered-servers nil
  "List of server names currently enrolled under Agent coverage.")

(defvar-local nnus-category--rows nil
  "Cached vector of Agent category plists shown in `*nnus-category*'.")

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

;;;; `*nnus-category*' rendering

(defun nnus-category--name-at-point ()
  "Return the category name on the current line, or nil."
  (or (get-text-property (point) 'nnus-category)
      (save-excursion
        (beginning-of-line)
        (get-text-property (point) 'nnus-category))))

(defun nnus-category--row-at-point ()
  "Return the category plist at point, or nil."
  (when-let* ((name (nnus-category--name-at-point)))
    (seq-find (lambda (c) (equal (plist-get c :name) name))
              nnus-category--rows)))

(defun nnus-category--goto-name (name)
  "Move point to the line belonging to category NAME."
  (when name
    (let ((pos (point-min))
          (end (point-max))
          (found nil))
      (while (and (< pos end) (not found))
        (let ((val (get-text-property pos 'nnus-category)))
          (if (equal val name)
              (setq found pos)
            (setq pos (or (next-single-property-change
                           pos 'nnus-category nil end)
                          end)))))
      (when found
        (goto-char found)
        (beginning-of-line)
        t))))

(defun nnus-category--format-fetch (cat)
  "Format concise fetch policy summary for category plist CAT."
  (let* ((mode (or (plist-get cat :fetch_mode) "none"))
         (rc (or (plist-get cat :recent_count) 200))
         (mb (or (plist-get cat :max_bytes) 0))
         (ml (or (plist-get cat :max_lines) 0))
         (uo (plist-get cat :unread_only))
         (base (if (equal mode "recent")
                   (format "recent(%d)" rc)
                 mode))
         (parts (list base)))
    (when (> mb 0)
      (push (format "<=%dB" mb) parts))
    (when (> ml 0)
      (push (format "<=%dL" ml) parts))
    (when (eq uo :false)
      (push "all-read" parts))
    (string-join (nreverse parts) ",")))

(defun nnus-category--format-expire (cat)
  "Format concise expiry policy summary for category plist CAT."
  (let ((rd (or (plist-get cat :expire_read_days) 7))
        (ud (or (plist-get cat :expire_unread_days) 30))
        (ew (or (plist-get cat :expirable_wait_days) 7))
        (fg (or (plist-get cat :forget_after_days) 0)))
    (if (> fg 0)
        (format "r:%dd u:%dd E:%dd f:%dd" rd ud ew fg)
      (format "r:%dd u:%dd E:%dd" rd ud ew))))

(defun nnus-category--format-row (cat width)
  "Format category plist CAT into a single aligned line for WIDTH."
  (let* ((name (or (plist-get cat :name) "default"))
         (fetch-s (nnus-category--format-fetch cat))
         (exp-s (nnus-category--format-expire cat))
         (grps (plist-get cat :groups))
         (glist (if (vectorp grps) (append grps nil) grps))
         (gcnt (length glist))
         (gtext (if (equal name "default")
                    "(fallback)"
                  (format "%d groups%s"
                          gcnt
                          (if (> gcnt 0)
                              (format ": %s"
                                      (string-join
                                       (seq-take glist 3) ", "))
                            ""))))
         (w (max 56 (or width 80)))
         (fetch-col 18)
         (exp-col 40)
         (grp-col 62)
         (gmax (max 10 (- w grp-col 1)))
         (line (concat
                "  "
                (nnus-render-fit-width name 14)
                (nnus-render-align-spacer fetch-col)
                (nnus-render-fit-width fetch-s 20)
                (nnus-render-align-spacer exp-col)
                (nnus-render-fit-width exp-s 20)
                (nnus-render-align-spacer grp-col)
                (nnus-render-fit-width gtext gmax))))
    (propertize line
                'nnus-category name
                'face (if (equal name "default")
                          'nnus-group-empty
                        'nnus-group-unread))))

(defun nnus-category--rows-layout (widget width)
  "Return rendered lines for the `*nnus-category*' block WIDGET at WIDTH."
  (let ((rows (widget-get widget :rows))
        (w (max 56 (or width 80))))
    (if (or (null rows) (= (length rows) 0))
        (propertize "  (no Agent categories)\n"
                    'face 'nnus-group-empty)
      (let* ((hdr (propertize
                   (concat
                    "  Category"
                    (nnus-render-align-spacer 18) "Fetch"
                    (nnus-render-align-spacer 40) "Expiry"
                    (nnus-render-align-spacer 62) "Groups\n")
                   'face 'nnus-ui-muted))
             (body (mapconcat
                    (lambda (cat) (nnus-category--format-row cat w))
                    (if (vectorp rows) (append rows nil) rows)
                    "\n")))
        (concat hdr body "\n")))))

(define-widget 'nnus-category-rows 'default
  "Top-level block widget rendering `*nnus-category*' rows."
  :textui-layout #'nnus-category--rows-layout
  :textui-attach #'nnus-window-block-attach)

(defun nnus-category--header ()
  "Build the classic header string for `*nnus-category*'."
  (let* ((status (if nnus-plugged "plugged" "UNPLUGGED"))
         (cov (if nnus-agent--covered-servers
                  (string-join nnus-agent--covered-servers ", ")
                "all online")))
    (propertize
     (format
      "Agent Categories  [%s]  covered: %s  (a/c/k/p/g/e/l/q)"
      status cov)
     'face 'nnus-header)))

(defun nnus-category--render-header-line ()
  "Return the sticky four-zone `header-line-format' for Agent categories."
  (let* ((action (if nnus-plugged
                     (propertize "[Agent]"
                                 'face 'nnus-header-line-action)
                   (propertize "[Offline]" 'face 'nnus-ui-warning)))
         (cov (if nnus-agent--covered-servers
                  (format "covered: %s"
                          (string-join nnus-agent--covered-servers ", "))
                "covered: all online"))
         (cnt (length (or nnus-category--rows []))))
    (nnus-render-header-line
     action "Categories" cov
     (format "%d categories" cnt)
     (window-body-width))))

(defun nnus-category--sync-header-line ()
  "Sync `*nnus-category*' `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-category--render-header-line)))))

(defun nnus-category--render (_width)
  "Render `*nnus-category*' as a TextUI top-level frame list."
  (nnus-category--sync-header-line)
  (let ((rows-block (list :type 'nnus-category-rows
                          :rows (or nnus-category--rows []))))
    (if nnus-ui-use-header-line
        (list rows-block)
      (list
       (list :type :text
             :value (nnus-category--header)
             :wrap 'greedy
             :align 'left)
       (list :type 'nnus-window-newline)
       rows-block))))

(defun nnus-category--goto-first ()
  "Move point to the first category row if any exists."
  (let ((pos (next-single-property-change
              (point-min) 'nnus-category)))
    (cond
     ((get-text-property (point-min) 'nnus-category)
      (goto-char (point-min))
      t)
     ((and pos (get-text-property pos 'nnus-category))
      (goto-char pos)
      (beginning-of-line)
      t))))

(defun nnus-category--reload ()
  "Reload Agent categories from `nnusd' and refresh `*nnus-category*'."
  (let* ((res (nnus-agent-apply-policy-result
               (car (nnus-ipc-call "agent.policy" '(:op "list")))))
         (cats (plist-get res :categories))
         (anchor (nnus-category--name-at-point)))
    (setq nnus-category--rows (or cats []))
    (when (buffer-live-p (current-buffer))
      (textui-refresh (current-buffer))
      (unless (and anchor (nnus-category--goto-name anchor))
        (nnus-category--goto-first)))
    res))

;;;; Interactive `*nnus-category*' commands

;;;###autoload
(defun nnus-enter-category-buffer ()
  "Open the `*nnus-category*' declarative Agent policy buffer."
  (interactive)
  (nnus-ipc-ensure-connection)
  (let* ((res (nnus-agent-apply-policy-result
               (car (nnus-ipc-call "agent.policy" '(:op "list")))))
         (cats (plist-get res :categories))
         (buf (nnus-window-open-role
               'category nnus-category-buffer-name
               #'nnus-category-mode #'nnus-category--render nil)))
    (with-current-buffer buf
      (setq nnus-category--rows (or cats []))
      (textui-refresh buf)
      (nnus-category--goto-first))
    buf))

;;;###autoload
(defun nnus-category-list ()
  "Refresh the list of declarative Agent categories."
  (interactive)
  (nnus-category--reload)
  (message "Listed %d Agent categories" (length nnus-category--rows)))

;;;###autoload
(defun nnus-category-add (name)
  "Create a new declarative Agent category named NAME."
  (interactive "sCategory name: ")
  (let ((trimmed (string-trim name)))
    (when (string-empty-p trimmed)
      (user-error "Category name cannot be empty"))
    (nnus-agent-apply-policy-result
     (car (nnus-ipc-call
           "agent.policy"
           (list :op "category-upsert" :category trimmed))))
    (nnus-category--reload)
    (nnus-category--goto-name trimmed)
    (message "Created Agent category %s" trimmed)))

;;;###autoload
(defun nnus-category-copy (new-name)
  "Copy the Agent category at point to NEW-NAME."
  (interactive "sNew category name: ")
  (let ((src (nnus-category--name-at-point))
        (dst (string-trim new-name)))
    (unless src
      (user-error "No category on current line"))
    (when (string-empty-p dst)
      (user-error "New category name cannot be empty"))
    (nnus-agent-apply-policy-result
     (car (nnus-ipc-call
           "agent.policy"
           (list :op "category-copy" :category src :to dst))))
    (nnus-category--reload)
    (nnus-category--goto-name dst)
    (message "Copied category %s to %s" src dst)))

;;;###autoload
(defun nnus-category-kill ()
  "Delete the Agent category at point."
  (interactive)
  (let ((name (nnus-category--name-at-point)))
    (unless name
      (user-error "No category on current line"))
    (when (equal name "default")
      (user-error "Cannot delete built-in default category"))
    (nnus-agent-apply-policy-result
     (car (nnus-ipc-call
           "agent.policy"
           (list :op "category-delete" :category name))))
    (nnus-category--reload)
    (message "Deleted Agent category %s" name)))

;;;###autoload
(defun nnus-category-edit-predicate ()
  "Edit the declarative fetch policy for the category at point."
  (interactive)
  (let* ((cat (or (nnus-category--row-at-point)
                  (user-error "No category on current line")))
         (name (plist-get cat :name))
         (cur-mode (or (plist-get cat :fetch_mode) "none"))
         (mode (completing-read
                (format "Fetch mode for %s (%s): " name cur-mode)
                '("none" "recent" "all") nil t nil nil cur-mode))
         (rc (if (equal mode "recent")
                 (read-number
                  "Recent article count: "
                  (or (plist-get cat :recent_count) 200))
               (or (plist-get cat :recent_count) 200)))
         (mb (read-number
              "Max article bytes (0 = unlimited): "
              (or (plist-get cat :max_bytes) 0)))
         (ml (read-number
              "Max article lines (0 = unlimited): "
              (or (plist-get cat :max_lines) 0)))
         (uo (if (y-or-n-p "Fetch unread articles only? ")
                 t :false)))
    (nnus-agent-apply-policy-result
     (car (nnus-ipc-call
           "agent.policy"
           (list :op "category-upsert"
                 :category name
                 :fetch_mode mode
                 :recent_count (max 0 (truncate rc))
                 :max_bytes (max 0 (truncate mb))
                 :max_lines (max 0 (truncate ml))
                 :unread_only uo))))
    (nnus-category--reload)
    (message "Updated fetch policy for %s" name)))

;;;###autoload
(defun nnus-category-edit-groups ()
  "Edit the comma-separated group list for the category at point."
  (interactive)
  (let* ((cat (or (nnus-category--row-at-point)
                  (user-error "No category on current line")))
         (name (plist-get cat :name)))
    (when (equal name "default")
      (user-error "Built-in default category holds unassigned groups"))
    (let* ((cur (plist-get cat :groups))
           (cur-list (if (vectorp cur) (append cur nil) cur))
           (raw (read-string
                 (format "Groups for %s (comma-separated): " name)
                 (string-join cur-list ", ")))
           (parsed (seq-filter
                    (lambda (s) (not (string-empty-p s)))
                    (mapcar #'string-trim
                            (split-string raw "," t)))))
      (nnus-agent-apply-policy-result
       (car (nnus-ipc-call
             "agent.policy"
             (list :op "category-upsert"
                   :category name
                   :groups (vconcat parsed)))))
      (nnus-category--reload)
      (message "Updated %d groups for category %s"
               (length parsed) name))))

;;;###autoload
(defun nnus-agent-customize-category ()
  "Edit fetch and local expiry policies for the category at point."
  (interactive)
  (let* ((cat (or (nnus-category--row-at-point)
                  (user-error "No category on current line")))
         (name (plist-get cat :name))
         (cur-mode (or (plist-get cat :fetch_mode) "none"))
         (mode (completing-read
                (format "Fetch mode for %s (%s): " name cur-mode)
                '("none" "recent" "all") nil t nil nil cur-mode))
         (rc (if (equal mode "recent")
                 (read-number
                  "Recent article count: "
                  (or (plist-get cat :recent_count) 200))
               (or (plist-get cat :recent_count) 200)))
         (rd (read-number
              "Expire read cache bodies after days (0 = never): "
              (or (plist-get cat :expire_read_days) 7)))
         (ud (read-number
              "Expire unread cache bodies after days (0 = never): "
              (or (plist-get cat :expire_unread_days) 30)))
         (ew (read-number
              "Wait days before E-marked articles expire: "
              (or (plist-get cat :expirable_wait_days) 7)))
         (fg (read-number
              "Forget overview headers after days (0 = disabled): "
              (or (plist-get cat :forget_after_days) 0))))
    (nnus-agent-apply-policy-result
     (car (nnus-ipc-call
           "agent.policy"
           (list :op "category-upsert"
                 :category name
                 :fetch_mode mode
                 :recent_count (max 0 (truncate rc))
                 :expire_read_days (max 0 (truncate rd))
                 :expire_unread_days (max 0 (truncate ud))
                 :expirable_wait_days (max 0 (truncate ew))
                 :forget_after_days (max 0 (truncate fg))))))
    (nnus-category--reload)
    (message "Customized Agent category %s" name)))

;;;###autoload
(defun nnus-category-exit ()
  "Exit `*nnus-category*' and return to `*nnus-group*'."
  (interactive)
  (let ((cbuf (current-buffer))
        (gbuf (get-buffer "*nnus-group*")))
    (when (buffer-live-p gbuf)
      (let ((win (nnus-window-display-in-role gbuf nil)))
        (select-window win)))
    (when (buffer-live-p cbuf)
      (kill-buffer cbuf))))

;;;; Keymap and major mode

(defvar-keymap nnus-category-mode-map
  :doc "Keymap for `nnus-category-mode'."
  "<remap> <self-insert-command>" #'undefined
  "0" #'digit-argument
  "1" #'digit-argument
  "2" #'digit-argument
  "3" #'digit-argument
  "4" #'digit-argument
  "5" #'digit-argument
  "6" #'digit-argument
  "7" #'digit-argument
  "8" #'digit-argument
  "9" #'digit-argument
  "-" #'negative-argument
  "l" #'nnus-category-list
  "a" #'nnus-category-add
  "c" #'nnus-category-copy
  "k" #'nnus-category-kill
  "p" #'nnus-category-edit-predicate
  "g" #'nnus-category-edit-groups
  "e" #'nnus-agent-customize-category
  "q" #'nnus-category-exit
  "C-c C-b" #'nnus-bug
  "C-c TAB" #'nnus-info-find-node)

;;;###autoload
(define-derived-mode nnus-category-mode textui-mode "nnus-Category"
  "Major mode for viewing and editing declarative Agent categories."
  (setq-local truncate-lines t)
  (setq-local cursor-type 'bar)
  (nnus-render-activate-theme-sync)
  (nnus-category--sync-header-line)
  (setq-local nnus-window-capture-anchor-function
              #'nnus-category--name-at-point)
  (setq-local nnus-window-restore-anchor-function
              #'nnus-category--goto-name))

(provide 'nnus-agent)
;;; nnus-agent.el ends here
