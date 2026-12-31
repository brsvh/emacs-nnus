;;; nnus-group.el --- Group buffer for nnus -*- lexical-binding: t; -*-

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

;; Major mode, keymap, pure-cursor navigation, and group-selection
;; entry points for `*nnus-group*'.  Core buffer state and TextUI
;; widget plumbing live in `nnus-group-core.el'; listing, marking,
;; sorting, sync, and lifecycle commands live in `nnus-group-ops.el'.

;;; Code:

(require 'cl-lib)
(require 'info)
(require 'nnus-group-core)
(require 'nnus-group-ops)
(require 'nnus-ipc)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)

(autoload 'nnus-agent-sync-state "nnus-agent"
  "Refresh cached plugged state and covered servers from `nnusd'." nil)
(autoload 'nnus-agent-toggle-plugged "nnus-agent"
  "Toggle whether nnus is plugged or unplugged." t)
(autoload 'nnus-agent-toggle-group-plugged "nnus-agent"
  "Toggle offline status of the server owning the group at point." t)
(autoload 'nnus-enter-category-buffer "nnus-category"
  "Open the `*nnus-category*' declarative Agent policy buffer." t)
(autoload 'nnus-agent-add-group "nnus-agent"
  "Assign target groups to an Agent category." t)
(autoload 'nnus-agent-remove-group "nnus-agent"
  "Return target groups to the default Agent category." t)
(autoload 'nnus-agent-fetch-session "nnus-agent"
  "Fetch policy-eligible bodies across all groups." t)
(autoload 'nnus-agent-fetch-groups "nnus-agent"
  "Fetch policy-eligible bodies for target groups." t)
(autoload 'nnus-agent-synchronize-flags "nnus-agent"
  "Synchronize pending offline flags with remote servers." t)
(autoload 'nnus-group-read-ephemeral-search-group "nnus-search"
  "Open an ephemeral search Summary buffer." t)
(autoload 'nnus-group-make-search-group "nnus-search"
  "Create a persistent search group." t)
(autoload 'nnus-topic-mode "nnus-topic"
  "Minor mode for organizing `*nnus-group*' into foldable topics." t)
(autoload 'nnus-group-enter-server-mode "nnus-server"
  "Open the `*nnus-server*' buffer." t)
(autoload 'nnus-group-browse-foreign-server "nnus-browse"
  "Browse a foreign read-only NNTP server." t)
(autoload 'nnus-group-list-active "nnus-server"
  "List active groups from a server in `*nnus-browse*'." t)
(autoload 'nnus-group-find-new-groups "nnus-server"
  "Scan servers for newly available groups." t)
(autoload 'nnus-group-check-bogus-groups "nnus-server"
  "Check subscribed groups for bogus or removed entries." t)
(autoload 'nnus-summary-open "nnus-summary"
  "Open `*nnus-summary*' for a newsgroup." nil)
(autoload 'nnus-summary-open-search "nnus-summary"
  "Open `*nnus-summary*' for an ephemeral search query." nil)
(autoload 'nnus-summary-resolve-selection "nnus-summary"
  "Resolve Gnus-compatible article count selection for group entry."
  nil)
(declare-function nnus-summary-current-gid "nnus-summary"
                  (&optional buffer))

;;;; Pure-cursor navigation commands

(defun nnus-group-next-group (&optional n)
  "Move cursor to the Nth next group without entering it."
  (interactive "p")
  (nnus-group-move-matching (or n 1) #'identity))

(defun nnus-group-prev-group (&optional n)
  "Move cursor to the Nth previous group without entering it."
  (interactive "p")
  (nnus-group-move-matching (- (or n 1)) #'identity))

(defun nnus-group-next-unread-group (&optional n)
  "Move cursor to the Nth next unread group without entering it."
  (interactive "p")
  (nnus-group-move-matching
   (or n 1) (lambda (r) (> (nnus-group-row-unread r) 0))))

(defun nnus-group-prev-unread-group (&optional n)
  "Move cursor to the Nth previous unread group without entering it."
  (interactive "p")
  (nnus-group-move-matching
   (- (or n 1)) (lambda (r) (> (nnus-group-row-unread r) 0))))

(defun nnus-group-next-unread-group-same-level (&optional n)
  "Move cursor to the Nth next unread group at the current level."
  (interactive "p")
  (let* ((cur (nnus-group-row-at-point))
         (lvl (and cur (nnus-group-row-level cur))))
    (unless lvl
      (user-error "No group on current line"))
    (nnus-group-move-matching
     (or n 1)
     (lambda (r)
       (and (> (nnus-group-row-unread r) 0)
            (= (nnus-group-row-level r) lvl))))))

(defun nnus-group-prev-unread-group-same-level (&optional n)
  "Move cursor to the Nth previous unread group at the current level."
  (interactive "p")
  (let* ((cur (nnus-group-row-at-point))
         (lvl (and cur (nnus-group-row-level cur))))
    (unless lvl
      (user-error "No group on current line"))
    (nnus-group-move-matching
     (- (or n 1))
     (lambda (r)
       (and (> (nnus-group-row-unread r) 0)
            (= (nnus-group-row-level r) lvl))))))

(defun nnus-group-first-unread-group ()
  "Move cursor to the first displayed group with unread articles."
  (interactive)
  (let ((row (seq-find (lambda (r) (> (nnus-group-row-unread r) 0))
                       (nnus-group-visible-rows))))
    (if row
        (nnus-group-goto-gid (nnus-group-row-gid row))
      (message "No unread groups"))))

(defun nnus-group-best-unread-group ()
  "Move cursor to the highest-priority (lowest-level) unread group."
  (interactive)
  (let ((best nil))
    (dolist (row (nnus-group-visible-rows))
      (when (> (nnus-group-row-unread row) 0)
        (when (or (null best)
                  (< (nnus-group-row-level row)
                     (nnus-group-row-level best)))
          (setq best row))))
    (if best
        (nnus-group-goto-gid (nnus-group-row-gid best))
      (message "No unread groups"))))

(defun nnus-group-jump-to-group (group)
  "Move cursor to newsgroup GROUP, adding it to the list if needed."
  (interactive
   (let* ((all (nnus-group-query-rows
                '(:min_level 1 :max_level 9 :with_desc t)))
          (names (mapcar #'nnus-group-row-name all)))
     (list (completing-read "Jump to group: " names nil t))))
  (let ((found (seq-find (lambda (r)
                           (equal (nnus-group-row-name r) group))
                         (nnus-group-rows))))
    (unless found
      (let* ((all (nnus-group-query-rows
                   '(:min_level 1 :max_level 9 :with_desc t)))
             (row (seq-find (lambda (r)
                              (equal (nnus-group-row-name r) group))
                            all)))
        (unless row
          (user-error "No such group: %s" group))
        (setq found row)
        (nnus-group-set-rows
         (append (nnus-group-rows) (list row))
         nil nil (nnus-group-row-gid row))))
    (nnus-group-goto-gid (nnus-group-row-gid found))))

;;;; Group selection and Summary entry

(defun nnus-group--open-row-summary
    (row &optional all ephemeral no-switch select-first)
  "Enter `*nnus-summary*' for group ROW with prefix ALL and EPHEMERAL.
When NO-SWITCH is nil and `*nnus-summary*' is already open for ROW
without an explicit ALL prefix, simply switch to the existing buffer.
When SELECT-FIRST is non-nil, auto-display the landing article."
  (let* ((gid (nnus-group-row-gid row))
         (name (nnus-group-row-name row))
         (unread (nnus-group-row-unread row))
         (ticked (nnus-group-row-ticked row))
         (total (nnus-group-row-total row))
         (existing (get-buffer "*nnus-summary*")))
    (if (and (not no-switch)
             (not all)
             (not ephemeral)
             (buffer-live-p existing)
             (eql (nnus-summary-current-gid existing) gid))
        (let ((win (nnus-window-display-in-role existing nil)))
          (select-window win)
          existing)
      (let ((sel (nnus-summary-resolve-selection
                  name unread ticked total all ephemeral))
            (kind (nnus-group-row-kind row)))
        (when sel
          (nnus-summary-open :group gid
                             :all (plist-get sel :all)
                             :last (plist-get sel :last)
                             :ephemeral ephemeral
                             :mode (when (memq kind '(2 3)) 'flat)
                             :return-to 'group
                             :select-first select-first))))))

(defun nnus-group-select-group (&optional all)
  "Select the newsgroup at point without auto-selecting an article.
With prefix argument ALL, include already-read articles; a positive
numeric ALL fetches the latest N articles and a negative numeric ALL
fetches the oldest N articles."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row all nil nil nil)))

(defun nnus-group-read-group (&optional all no-article)
  "Read news in the newsgroup at point.
Prefix argument ALL follows the same rules as
`nnus-group-select-group'.  Unless NO-ARTICLE is non-nil, auto-select
the first unread article when `nnus-summary-auto-select-first' is
non-nil."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary
     row all nil t
     (and (not no-article)
          (if (boundp 'nnus-summary-auto-select-first)
              nnus-summary-auto-select-first
            t)))))

(defun nnus-group-visible-select-group (&optional all)
  "Select the current group without hiding already-read articles.
Optional numeric prefix ALL limits to the N latest or oldest articles."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row (or all '(4)) nil t)))

(defun nnus-group-quick-select-group (&optional all)
  "Select the current group quickly, skipping extra hooks.
Optional prefix argument ALL selects read or N articles."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row all nil t)))

(defun nnus-group-select-group-ephemerally (&optional all)
  "Select the current group ephemerally without updating marks.
Optional prefix argument ALL selects read or N articles."
  (interactive "P")
  (let ((row (nnus-group-row-at-point)))
    (unless row
      (user-error "No group on current line"))
    (nnus-group--open-row-summary row all t t)))

(defun nnus-group-read-ephemeral-group (server group &optional all)
  "Open GROUP on SERVER as an ephemeral Summary view.
With prefix argument ALL, include already-read articles or select N
articles."
  (interactive
   (let* ((sres (car (nnus-ipc-call "server.list")))
          (srows (plist-get sres :rows))
          (snames (if (vectorp srows)
                      (cl-loop for i below (length srows)
                               collect (aref (aref srows i) 2))
                    nil))
          (srv (completing-read "Server: " snames nil nil nil nil
                                (car snames)))
          (grp (read-string (format "Ephemeral group on %s: " srv))))
     (list srv grp current-prefix-arg)))
  (when (string-empty-p (string-trim group))
    (user-error "Group name must not be empty"))
  (let ((last (and (integerp all) (/= all 0) all)))
    (nnus-summary-open :server (string-trim server)
                       :group-name (string-trim group)
                       :all (or (not (null all)) t)
                       :last last
                       :ephemeral t
                       :return-to 'group)))

(defun nnus-mouse-pick-group (event)
  "Select the newsgroup clicked by mouse EVENT."
  (interactive "e")
  (mouse-set-point event)
  (when-let* ((gid (nnus-group-gid-at-point)))
    (nnus-group-goto-gid gid))
  (nnus-group-select-group))

;;;; Keymap and major mode

(defun nnus-group--make-set-map (cmd)
  "Build a sub-keymap binding the 11 group-set subkeys to CMD."
  (let ((map (define-keymap)))
    (dolist (key '("!" "?" "c" "l" "M" "m" "A" "u" "s" "z" "k"))
      (keymap-set map key cmd))
    map))

(defvar-keymap nnus-group-agent-map
  :doc "Prefix keymap for declarative Agent commands in `*nnus-group*'."
  "j" #'nnus-agent-toggle-plugged
  "o" #'nnus-agent-toggle-group-plugged
  "c" #'nnus-enter-category-buffer
  "a" #'nnus-agent-add-group
  "r" #'nnus-agent-remove-group
  "s" #'nnus-agent-fetch-session
  "u" #'nnus-agent-fetch-groups
  "Y" #'nnus-agent-synchronize-flags)

(defvar-keymap nnus-group-mode-map
  :doc "Keymap for `nnus-group-mode'."
  ;; Suppress unbound printable keys and special-mode defaults.
  "<remap> <self-insert-command>" #'undefined
  "M-u" #'undefined
  "h" #'undefined
  ;; Numeric prefix arguments and buffer bounds.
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
  "<" #'beginning-of-buffer
  ">" #'end-of-buffer
  "M-i" #'nnus-symbolic-argument
  ;; Pure-cursor movement.
  "n" #'nnus-group-next-unread-group
  "p" #'nnus-group-prev-unread-group
  "DEL" #'nnus-group-prev-unread-group
  "<delete>" #'nnus-group-prev-unread-group
  "N" #'nnus-group-next-group
  "P" #'nnus-group-prev-group
  "M-n" #'nnus-group-next-unread-group-same-level
  "M-p" #'nnus-group-prev-unread-group-same-level
  "," #'nnus-group-best-unread-group
  "." #'nnus-group-first-unread-group
  "j" #'nnus-group-jump-to-group
  ;; Subscription, level, kill, yank, and transpose.
  "u" #'nnus-group-toggle-subscription-at-point
  "U" #'nnus-group-toggle-subscription
  "C-k" #'nnus-group-kill-group
  "C-w" #'nnus-group-kill-region
  "C-y" #'nnus-group-yank-group
  "C-x C-t" #'nnus-group-transpose-groups
  "S t" #'nnus-group-toggle-subscription-at-point
  "S s" #'nnus-group-toggle-subscription
  "S l" #'nnus-group-set-current-level
  "S k" #'nnus-group-kill-group
  "S w" #'nnus-group-kill-region
  "S y" #'nnus-group-yank-group
  "S z" #'nnus-group-kill-all-zombies
  "S C-k" #'nnus-group-kill-level
  ;; Session-only process marks (`#' and `M' prefix).
  "#" #'nnus-group-mark-group
  "M-#" #'nnus-group-unmark-group
  "M-&" #'nnus-group-universal-argument
  "M m" #'nnus-group-mark-group
  "M u" #'nnus-group-unmark-group
  "M U" #'nnus-group-unmark-all-groups
  "M b" #'nnus-group-mark-buffer
  "M r" #'nnus-group-mark-regexp
  "M w" #'nnus-group-mark-region
  ;; Group sorting (`C-c C-s', `G S *', `G P *').
  "C-c C-s" #'nnus-group-sort-groups
  "G S s" #'nnus-group-sort-groups
  "G S a" #'nnus-group-sort-groups-by-alphabet
  "G S n" #'nnus-group-sort-groups-by-real-name
  "G S u" #'nnus-group-sort-groups-by-unread
  "G S l" #'nnus-group-sort-groups-by-level
  "G S m" #'nnus-group-sort-groups-by-method
  "G S r" #'nnus-group-sort-groups-by-rank
  "G P s" #'nnus-group-sort-selected-groups
  "G P a" #'nnus-group-sort-selected-groups-by-alphabet
  "G P n" #'nnus-group-sort-selected-groups-by-real-name
  "G P u" #'nnus-group-sort-selected-groups-by-unread
  "G P l" #'nnus-group-sort-selected-groups-by-level
  "G P m" #'nnus-group-sort-selected-groups-by-method
  "G P r" #'nnus-group-sort-selected-groups-by-rank
  ;; Catch-up and clear data.
  "c" #'nnus-group-catchup-current
  "C" #'nnus-group-catchup-current-all
  "M-c" #'nnus-group-clear-data
  ;; Read-only listing and composable set operations (`A' prefix).
  "t" #'nnus-topic-mode
  "^" #'nnus-group-enter-server-mode
  "B" #'nnus-group-browse-foreign-server
  "F" #'nnus-group-find-new-groups
  "b" #'nnus-group-check-bogus-groups
  "l" #'nnus-group-list-groups
  "L" #'nnus-group-list-all-groups
  "A A" #'nnus-group-list-active
  "A s" #'nnus-group-list-groups
  "A u" #'nnus-group-list-all-groups
  "A l" #'nnus-group-list-level
  "A m" #'nnus-group-list-matching
  "A M" #'nnus-group-list-all-matching
  "A a" #'nnus-group-apropos
  "A d" #'nnus-group-description-apropos
  "A k" #'nnus-group-list-killed
  "A z" #'nnus-group-list-zombies
  "A !" #'nnus-group-list-ticked
  "A ?" #'nnus-group-list-dormant
  "A c" #'nnus-group-list-persistent
  "A p" (nnus-group--make-set-map #'nnus-group-list-plus)
  "A f" (nnus-group--make-set-map #'nnus-group-list-flush)
  "A /" (nnus-group--make-set-map #'nnus-group-list-limit)
  ;; Local expiry and declarative Agent policy (`C-c C-x', `J *').
  "C-c C-x" #'nnus-group-expire-articles
  "C-c C-M-x" #'nnus-group-expire-all-groups
  "J" nnus-group-agent-map
  ;; Help and description commands (`H' and `C-c' control sequences).
  "H v" #'nnus-group-version
  "H d" #'nnus-group-describe-group
  "V" #'nnus-group-version
  "?" #'nnus-group-describe-briefly
  "M-d" #'nnus-group-describe-all-groups
  "C-c C-d" #'nnus-group-describe-group
  "C-c C-a" #'nnus-group-apropos
  "C-c C-M-a" #'nnus-group-description-apropos
  "C-c C-l" #'nnus-group-list-killed
  "C-c TAB" #'nnus-info-find-node
  "C-c C-b" #'nnus-bug
  ;; Sync commands (explicitly overriding special-mode `g').
  "g" #'nnus-group-get-new-news
  "M-g" #'nnus-group-get-new-news-this-group
  "C-c M-g" #'nnus-group-activate-all-groups
  ;; Session lifecycle commands.
  "q" #'nnus-group-exit
  "Q" #'nnus-group-quit
  "z" #'nnus-group-suspend
  "s" #'nnus-group-save-newsrc
  "R" #'nnus-group-restart
  ;; Group selection and mouse links.
  "RET" #'nnus-group-select-group
  "=" #'nnus-group-select-group
  "SPC" #'nnus-group-read-group
  "M-SPC" #'nnus-group-visible-select-group
  "M-RET" #'nnus-group-quick-select-group
  "C-M-<return>" #'nnus-group-select-group-ephemerally
  "G M" #'nnus-group-read-ephemeral-group
  "G R" #'nnus-group-make-rss-group
  "G G" #'nnus-group-read-ephemeral-search-group
  "G g" #'nnus-group-make-search-group
  "G m" #'nnus-group-make-group
  "G r" #'nnus-group-rename-group
  "G DEL" #'nnus-group-delete-group
  "G <delete>" #'nnus-group-delete-group
  "G x" #'nnus-group-expunge-group
  "<mouse-2>" #'nnus-mouse-pick-group
  "<follow-link>" 'mouse-face)

;;;###autoload
(define-derived-mode nnus-group-mode textui-mode "nnus-Group"
  "Major mode for browsing newsgroups and folders in nnus."
  (nnus-group-core-setup-mode))

;;;###autoload
(defun nnus-group-open (&optional all-groups)
  "Connect to `nnusd' and open the `*nnus-group*' buffer.
With prefix argument ALL-GROUPS, list all groups up to
`nnus-group-default-level' including read groups."
  (interactive "P")
  (nnus-ipc-ensure-connection)
  (nnus-agent-sync-state)
  (let* ((max-lvl nnus-group-default-level)
         (unread-params (list :min_level 1
                              :max_level max-lvl
                              :unread_only t
                              :with_desc t))
         (all-params (list :min_level 1
                           :max_level max-lvl
                           :with_desc t))
         (params (if all-groups all-params unread-params))
         (label (if all-groups
                    (format "all <=%d" max-lvl)
                  (format "unread <=%d" max-lvl)))
         (rows (nnus-group-query-rows params)))
    (when (and (null rows) (not all-groups))
      (setq params all-params
            label (format "all <=%d" max-lvl)
            rows (nnus-group-query-rows params)))
    (let ((buf (nnus-window-open-role
                'group nnus-group-buffer-name
                #'nnus-group-mode #'nnus-group-render nil)))
      (with-current-buffer buf
        (when-let* ((sbuf (get-buffer "*nnus-summary*")))
          (when (fboundp 'nnus-summary-current-gid)
            (nnus-group-set-active-gid
             (nnus-summary-current-gid sbuf))))
        (nnus-group-set-rows rows label (list :params params)))
      buf)))

(provide 'nnus-group)
;;; nnus-group.el ends here
