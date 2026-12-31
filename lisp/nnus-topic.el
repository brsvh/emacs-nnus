;;; nnus-topic.el --- Topic minor mode for nnus -*- lexical-binding: t; -*-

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

;; Hierarchical topic minor mode for `*nnus-group*'.  Organizes
;; displayed groups into nested foldable topics persisted in `nnusd'
;; while rendering the entire tree in one block widget without calling
;; `string-pixel-width'.

;;; Code:

(require 'cl-lib)
(require 'nnus-util)
(require 'nnus-faces)
(require 'nnus-group-format)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)

(defvar-local nnus-topic--topics nil
  "List of topic row vectors `[TID PARENT NAME POS HIDDEN]'.")

(defvar-local nnus-topic--members nil
  "List of topic membership vectors `[TID GID POS]'.")

(defvar-local nnus-topic--by-id nil
  "Hash table mapping topic ID to its row vector.")

(defvar-local nnus-topic--children nil
  "Hash table mapping parent topic ID (or nil) to child topic IDs.")

(defvar-local nnus-topic--member-gids nil
  "Hash table mapping topic ID to ordered member group IDs.")

(defvar-local nnus-topic--assigned-gids nil
  "Hash table of group IDs belonging to at least one topic.")

(defvar-local nnus-topic--show-empty t
  "When non-nil, display topics with zero visible member groups.")

(defsubst nnus-topic--row-tid (row)
  "Return topic ID from positional ROW."
  (aref row 0))

(defsubst nnus-topic--row-parent (row)
  "Return parent topic ID (or nil) from positional ROW."
  (aref row 1))

(defsubst nnus-topic--row-name (row)
  "Return topic name string from positional ROW."
  (aref row 2))

(defsubst nnus-topic--row-pos (row)
  "Return sibling order position from positional ROW."
  (aref row 3))

(defsubst nnus-topic--row-hidden-p (row)
  "Return non-nil when topic ROW is folded/hidden."
  (let ((v (aref row 4)))
    (and v (not (eq v :false)))))

(defun nnus-topic-show-empty-p ()
  "Return non-nil when empty topics are currently displayed."
  nnus-topic--show-empty)

(defun nnus-topic-tid-at-point ()
  "Return topic ID if point is on a topic header line, else nil."
  (or (get-text-property (point) 'nnus-tid)
      (get-text-property (line-beginning-position) 'nnus-tid)))

(defun nnus-topic--owner-at-point ()
  "Return owning topic ID if point is on a topic member group line."
  (or (get-text-property (point) 'nnus-topic-owner)
      (get-text-property (line-beginning-position) 'nnus-topic-owner)))

(defun nnus-topic--current-topic ()
  "Return topic ID at point or owning the group at point, or nil."
  (or (nnus-topic-tid-at-point)
      (nnus-topic--owner-at-point)))

(defun nnus-topic--require-topic ()
  "Return current topic ID, or signal a user error if none."
  (or (nnus-topic--current-topic)
      (user-error "No topic at point")))

(defun nnus-topic--rebuild-indexes ()
  "Rebuild hash-table tree indexes from `nnus-topic--topics'."
  (let ((by-id (make-hash-table
                :test 'eql :size (max 16 (length nnus-topic--topics))))
        (children (make-hash-table
                   :test 'eql
                   :size (max 16 (length nnus-topic--topics))))
        (members (make-hash-table
                  :test 'eql
                  :size (max 16 (length nnus-topic--topics))))
        (assigned (make-hash-table
                   :test 'eql
                   :size (max 32 (length nnus-topic--members)))))
    (dolist (row nnus-topic--topics)
      (let ((tid (nnus-topic--row-tid row))
            (parent (nnus-topic--row-parent row)))
        (puthash tid row by-id)
        (puthash parent (cons tid (gethash parent children)) children)))
    (maphash (lambda (parent list)
               (puthash parent (nreverse list) children))
             children)
    (dolist (m nnus-topic--members)
      (let ((tid (aref m 0))
            (gid (aref m 1)))
        (puthash tid (cons gid (gethash tid members)) members)
        (puthash gid t assigned)))
    (maphash (lambda (tid list)
               (puthash tid (nreverse list) members))
             members)
    (setq nnus-topic--by-id by-id
          nnus-topic--children children
          nnus-topic--member-gids members
          nnus-topic--assigned-gids assigned)))

(defun nnus-topic--refresh ()
  "Synchronously refresh `*nnus-group*' if TextUI has a width."
  (when (and (derived-mode-p 'textui-mode)
             (or (get-buffer-window (current-buffer) t)
                 (bound-and-true-p textui--last-width)))
    (textui-refresh (current-buffer))))

(defun nnus-topic--reload (&optional keep-tid keep-gid)
  "Fetch topic tree from `nnusd', rebuild indexes, and refresh view.
KEEP-TID or KEEP-GID restores point after redrawing."
  (let* ((prev-tid (or keep-tid (nnus-topic-tid-at-point)))
         (prev-gid (or keep-gid (nnus-group-gid-at-point)))
         (res (car (nnus-ipc-call "topic.list" '())))
         (raw-rows (plist-get res :rows))
         (raw-members (plist-get res :members))
         (show-empty (plist-get res :show_empty)))
    (setq nnus-topic--topics
          (if (vectorp raw-rows) (append raw-rows nil) raw-rows)
          nnus-topic--members
          (if (vectorp raw-members) (append raw-members nil) raw-members)
          nnus-topic--show-empty
          (if (eq show-empty :false) nil t))
    (nnus-topic--rebuild-indexes)
    (nnus-topic--refresh)
    (cond
     ((and prev-tid (nnus-group-goto-tid prev-tid)) t)
     ((and prev-gid (nnus-group-goto-gid prev-gid)) t)
     (t (nnus-group-goto-first-row)))))

(defun nnus-topic--ordered-member-rows (tid)
  "Return displayed group row vectors for topic TID in persisted order."
  (let ((gids (and nnus-topic--member-gids
                   (gethash tid nnus-topic--member-gids)))
        (out nil)
        (prev-pos most-negative-fixnum)
        (sorted-p t))
    (when gids
      (dolist (gid gids)
        (when-let* ((row (nnus-group-row-by-gid gid)))
          (let ((p (aref row 9)))
            (when (< p prev-pos)
              (setq sorted-p nil))
            (setq prev-pos p)
            (push row out))))
      (setq out (nreverse out))
      (when (and (not sorted-p) (cdr out))
        (setq out (sort out (lambda (a b)
                              (< (aref a 9) (aref b 9)))))))
    out))

(defun nnus-topic-subtree-gids (tid &optional displayed-only)
  "Return deduplicated group IDs under topic TID and its descendants.
When DISPLAYED-ONLY is non-nil, include only groups currently displayed
in `*nnus-group*'."
  (let ((seen-tids (make-hash-table :test 'eql))
        (seen-gids (make-hash-table :test 'eql))
        (acc nil))
    (cl-labels
        ((walk (node)
           (unless (gethash node seen-tids)
             (puthash node t seen-tids)
             (dolist (gid (and nnus-topic--member-gids
                               (gethash node nnus-topic--member-gids)))
               (when (and (not (gethash gid seen-gids))
                          (or (not displayed-only)
                              (nnus-group-row-by-gid gid)))
                 (puthash gid t seen-gids)
                 (push gid acc)))
             (dolist (child (and nnus-topic--children
                                 (gethash node nnus-topic--children)))
               (walk child)))))
      (walk tid))
    (nreverse acc)))

(defun nnus-topic--compute-stats ()
  "Compute `(GROUPS UNREAD TICKED MARKED ERRORS)' per topic ID."
  (let ((stats (make-hash-table
                :test 'eql :size (max 16 (length nnus-topic--topics))))
        (visiting (make-hash-table :test 'eql))
        (pmarks (nnus-group-process-marks)))
    (cl-labels
        ((calc (tid)
           (or (gethash tid stats)
               (if (gethash tid visiting)
                   '(0 0 0 0 0)
                 (puthash tid t visiting)
                 (let ((gcount 0)
                       (ucount 0)
                       (tcount 0)
                       (mcount 0)
                       (ecount 0))
                   (dolist (gid (and nnus-topic--member-gids
                                     (gethash tid
                                              nnus-topic--member-gids)))
                     (when-let* ((row (nnus-group-row-by-gid gid)))
                       (setq gcount (1+ gcount)
                             ucount (+ ucount
                                       (or (nnus-group-row-unread row)
                                           0))
                             tcount (+ tcount
                                       (or (nnus-group-row-ticked row)
                                           0)))
                       (when (and (hash-table-p pmarks)
                                  (gethash gid pmarks))
                         (setq mcount (1+ mcount)))
                       (when (nnus-group-format-row-has-error-p
                              row (nnus-group-row-health gid))
                         (setq ecount (1+ ecount)))))
                   (dolist (child (and nnus-topic--children
                                       (gethash tid
                                                nnus-topic--children)))
                     (let ((sub (calc child)))
                       (setq gcount (+ gcount (nth 0 sub))
                             ucount (+ ucount (nth 1 sub))
                             tcount (+ tcount (nth 2 sub))
                             mcount (+ mcount (nth 3 sub))
                             ecount (+ ecount (nth 4 sub)))))
                   (let ((res (list gcount ucount tcount mcount ecount)))
                     (puthash tid res stats)
                     res))))))
      (dolist (row nnus-topic--topics)
        (calc (nnus-topic--row-tid row))))
    stats))

(defun nnus-topic--format-tree (rows ctx)
  "Render hierarchical topic tree over ROWS using CTX.
Delegates pure formatting to `nnus-group-format-viewport'."
  (let* ((ascii-p (eq (plist-get ctx :gstyle) 'ascii))
         (entries nil))
    (when (or nnus-topic--topics rows)
      (let ((stats (nnus-topic--compute-stats))
            (visited (make-hash-table :test 'eql)))
        (cl-labels
            ((emit-topic (tid depth)
               (unless (gethash tid visited)
                 (puthash tid t visited)
                 (when-let* ((trow (and nnus-topic--by-id
                                        (gethash tid
                                                 nnus-topic--by-id))))
                   (let* ((st (or (gethash tid stats) '(0 0 0 0 0)))
                          (gcount (nth 0 st))
                          (hidden (nnus-topic--row-hidden-p trow)))
                     (when (or nnus-topic--show-empty (> gcount 0))
                       (push (list :kind 'topic
                                   :row trow
                                   :depth depth
                                   :stats st)
                             entries)
                       (unless hidden
                         (dolist (grow (nnus-topic--ordered-member-rows
                                        tid))
                           (push (list :kind 'group
                                       :row grow
                                       :depth (1+ depth)
                                       :owner tid)
                                 entries))
                         (dolist (child (and nnus-topic--children
                                             (gethash
                                              tid
                                              nnus-topic--children)))
                           (emit-topic child (1+ depth))))))))))
          (dolist (root (and nnus-topic--children
                             (gethash nil nnus-topic--children)))
            (emit-topic root 0)))
        (let ((ungrouped
               (seq-remove
                (lambda (row)
                  (and nnus-topic--assigned-gids
                       (gethash (nnus-group-row-gid row)
                                nnus-topic--assigned-gids)))
                rows)))
          (when ungrouped
            (when nnus-topic--topics
              (push (list :kind 'ungrouped :depth 0) entries))
            (dolist (row ungrouped)
              (push (list :kind 'group :row row :depth 0 :owner nil)
                    entries))))))
    (let ((notice
           (cond
            ((and (null nnus-topic--topics) (null rows))
             (cons "No topics or groups shown."
                   (if ascii-p "[T n] new topic | [L] list all"
                     "[T n] new topic · [L] list all")))
            (t
             (cons "All topics hidden."
                   (if ascii-p "[T H] show empty | [L] list all"
                     "[T H] show empty · [L] list all"))))))
      (nnus-group-format-viewport
       (append (list :entries (nreverse entries)
                     :empty-notice notice)
               ctx)))))

(defun nnus-topic--read-topic-id (prompt &optional allow-empty)
  "Prompt for a topic name with PROMPT and return its topic ID.
When ALLOW-EMPTY is non-nil, an empty string returns nil."
  (let* ((names (mapcar #'nnus-topic--row-name nnus-topic--topics))
         (choice (completing-read prompt names nil (not allow-empty))))
    (if (and allow-empty (string-empty-p choice))
        nil
      (let ((row (seq-find (lambda (r)
                             (equal (nnus-topic--row-name r) choice))
                           nnus-topic--topics)))
        (unless row
          (user-error "No such topic: %s" choice))
        (nnus-topic--row-tid row)))))

;;;; Interactive topic commands

(defun nnus-topic-create-topic (name &optional top-level)
  "Create a new topic named NAME under the current topic.
With prefix argument TOP-LEVEL, create a top-level topic."
  (interactive
   (list (read-string "New topic name: ")
         current-prefix-arg))
  (let* ((parent (if top-level nil (nnus-topic--current-topic)))
         (params (if parent
                     (list :name name :parent parent)
                   (list :name name)))
         (res (car (nnus-ipc-call "topic.create" params)))
         (tid (plist-get res :topic_id)))
    (nnus-topic--reload tid nil)
    (message "Created topic `%s'" name)))

(defun nnus-topic-rename (new-name)
  "Rename the current topic to NEW-NAME."
  (interactive
   (let* ((tid (nnus-topic--require-topic))
          (cur (and nnus-topic--by-id (gethash tid nnus-topic--by-id)))
          (old (if cur (nnus-topic--row-name cur) "")))
     (list (read-string (format "Rename topic `%s' to: " old) old))))
  (let ((tid (nnus-topic--require-topic)))
    (nnus-ipc-call "topic.rename"
                   (list :topic_id tid :name new-name))
    (nnus-topic--reload tid nil)
    (message "Renamed topic to `%s'" new-name)))

(defun nnus-topic-delete ()
  "Delete the current topic, moving its children and groups to parent."
  (interactive)
  (let* ((tid (nnus-topic--require-topic))
         (row (and nnus-topic--by-id (gethash tid nnus-topic--by-id)))
         (parent (and row (nnus-topic--row-parent row)))
         (name (if row (nnus-topic--row-name row) "")))
    (nnus-ipc-call "topic.delete" (list :topic_id tid))
    (nnus-topic--reload parent nil)
    (message "Deleted topic `%s'" name)))

(defun nnus-topic-indent (&optional unindent)
  "Indent the current topic under its preceding sibling.
With prefix argument UNINDENT, unindent to its grandparent instead."
  (interactive "P")
  (let* ((tid (nnus-topic--require-topic))
         (dir (if unindent -1 1)))
    (nnus-ipc-call "topic.indent" (list :topic_id tid :dir dir))
    (nnus-topic--reload tid nil)))

(defun nnus-topic-unindent ()
  "Unindent the current topic by one level toward top level."
  (interactive)
  (nnus-topic-indent t))

(defun nnus-topic-hide-topic (&optional toggle)
  "Fold (hide) the current topic.
With prefix argument TOGGLE, toggle its folded state instead."
  (interactive "P")
  (let* ((tid (nnus-topic--require-topic))
         (mode (if toggle "toggle" t)))
    (nnus-ipc-call "topic.hide" (list :topic_id tid :hidden mode))
    (nnus-topic--reload tid nil)))

(defun nnus-topic-show-topic ()
  "Expand (show) the current topic."
  (interactive)
  (let ((tid (nnus-topic--require-topic)))
    (nnus-ipc-call "topic.hide" (list :topic_id tid :hidden :false))
    (nnus-topic--reload tid nil)))

(defun nnus-topic-toggle-display-empty-topics ()
  "Toggle display of empty topics in `*nnus-group*'."
  (interactive)
  (let* ((res (car (nnus-ipc-call
                    "topic.hide" '(:show_empty "toggle"))))
         (show (not (eq (plist-get res :show_empty) :false))))
    (setq nnus-topic--show-empty show)
    (nnus-topic--refresh)
    (message "%s empty topics" (if show "Showing" "Hiding"))))

(defun nnus-topic-select-group (&optional all)
  "Toggle fold when on a topic header, or select the group at point.
Optional prefix argument ALL is forwarded to
`nnus-group-select-group'."
  (interactive "P")
  (if-let* ((tid (nnus-topic-tid-at-point)))
      (progn
        (nnus-ipc-call "topic.hide" (list :topic_id tid :hidden "toggle"))
        (nnus-topic--reload tid nil))
    (nnus-group-select-group all)))

(defun nnus-topic-read-group (&optional all)
  "Toggle fold when on a topic header, or read the group at point.
Optional prefix argument ALL is forwarded to `nnus-group-read-group'."
  (interactive "P")
  (if-let* ((tid (nnus-topic-tid-at-point)))
      (progn
        (nnus-ipc-call "topic.hide" (list :topic_id tid :hidden "toggle"))
        (nnus-topic--reload tid nil))
    (nnus-group-read-group all)))

(defun nnus-mouse-pick-topic (event)
  "Toggle a clicked topic header or select a clicked group on EVENT."
  (interactive "e")
  (mouse-set-point event)
  (cond
   ((nnus-topic-tid-at-point)
    (nnus-group-goto-tid (nnus-topic-tid-at-point)))
   ((nnus-group-gid-at-point)
    (nnus-group-goto-gid (nnus-group-gid-at-point))))
  (nnus-topic-select-group))

(defun nnus-topic-move-group (&optional arg)
  "Move process/prefix target groups to a prompted topic.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (from (nnus-topic--owner-at-point))
         (to (nnus-topic--read-topic-id
              "Move group(s) to topic (empty = ungrouped): " t))
         (params (list :targets (vconcat gids)
                       :to to
                       :copy :false)))
    (when from
      (setq params (plist-put params :from from)))
    (nnus-ipc-call "topic.move" params)
    (nnus-group-clear-process-marks gids)
    (nnus-topic--reload nil (car gids))
    (message "Moved %d group%s"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-topic-copy-group (&optional arg)
  "Copy process/prefix target groups into another topic.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (to (nnus-topic--read-topic-id "Copy group(s) to topic: ")))
    (nnus-ipc-call "topic.move"
                   (list :targets (vconcat gids) :to to :copy t))
    (nnus-group-clear-process-marks gids)
    (nnus-topic--reload nil (car gids))
    (message "Copied %d group%s"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-topic-remove-group (&optional arg)
  "Remove process/prefix target groups from the topic at point.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (let* ((gids (nnus-group-work-groups arg))
         (from (nnus-topic--owner-at-point))
         (params (if from
                     (list :targets (vconcat gids)
                           :from from :to nil :copy :false)
                   (list :targets (vconcat gids)
                         :to nil :copy :false))))
    (nnus-ipc-call "topic.move" params)
    (nnus-group-clear-process-marks gids)
    (nnus-topic--reload nil (car gids))
    (message "Removed %d group%s from topic"
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-topic--move-or-copy-matching (regexp to copy)
  "Move or copy groups matching REGEXP into topic TO when COPY."
  (let* ((all (nnus-group-query-rows '(:min_level 1 :max_level 9)))
         (gids (cl-loop for row in all
                        when (string-match-p
                              regexp (nnus-group-row-name row))
                        collect (nnus-group-row-gid row))))
    (unless gids
      (user-error "No groups match `%s'" regexp))
    (nnus-ipc-call "topic.move"
                   (list :targets (vconcat gids)
                         :to to
                         :copy (if copy t :false)))
    (nnus-topic--reload to nil)
    (message "%s %d matching group%s"
             (if copy "Copied" "Moved")
             (length gids) (if (= (length gids) 1) "" "s"))))

(defun nnus-topic-move-matching (regexp)
  "Move all groups whose names match REGEXP into a prompted topic."
  (interactive "sMove groups matching regexp: ")
  (let ((to (nnus-topic--read-topic-id
             "Move matching groups to topic (empty = ungrouped): " t)))
    (nnus-topic--move-or-copy-matching regexp to nil)))

(defun nnus-topic-copy-matching (regexp)
  "Copy all groups whose names match REGEXP into a prompted topic."
  (interactive "sCopy groups matching regexp: ")
  (let ((to (nnus-topic--read-topic-id
             "Copy matching groups to topic: ")))
    (nnus-topic--move-or-copy-matching regexp to t)))

(defun nnus-topic-jump-to-topic (tid)
  "Move point to topic TID, unfolding any collapsed ancestors."
  (interactive
   (list (nnus-topic--read-topic-id "Jump to topic: ")))
  (let ((ancestors nil)
        (cur (and nnus-topic--by-id
                  (when-let* ((r (gethash tid nnus-topic--by-id)))
                    (nnus-topic--row-parent r)))))
    (while cur
      (when-let* ((arow (gethash cur nnus-topic--by-id)))
        (when (nnus-topic--row-hidden-p arow)
          (push cur ancestors))
        (setq cur (nnus-topic--row-parent arow))))
    (when ancestors
      (dolist (aid ancestors)
        (nnus-ipc-call "topic.hide"
                       (list :topic_id aid :hidden :false)))
      (nnus-topic--reload tid nil))
    (unless (nnus-group-goto-tid tid)
      (setq nnus-topic--show-empty t)
      (nnus-topic--refresh)
      (nnus-group-goto-tid tid))))

(defun nnus-topic--move-topic (n)
  "Move point by N visible topic header lines."
  (let ((dir (if (< n 0) -1 1))
        (steps (abs n))
        (found nil))
    (save-excursion
      (beginning-of-line)
      (while (and (> steps 0) (= (forward-line dir) 0))
        (when (nnus-topic-tid-at-point)
          (setq found (line-beginning-position)
                steps (1- steps)))))
    (if found
        (progn
          (goto-char found)
          t)
      (message "No more topics")
      nil)))

(defun nnus-topic-goto-next-topic (&optional n)
  "Move cursor to the Nth next visible topic header."
  (interactive "p")
  (nnus-topic--move-topic (or n 1)))

(defun nnus-topic-goto-previous-topic (&optional n)
  "Move cursor to the Nth previous visible topic header."
  (interactive "p")
  (nnus-topic--move-topic (- (or n 1))))

(defun nnus-topic-mark-topic (&optional n)
  "Process-mark all displayed groups in the topic, or N groups.
When point is on a topic header line (or invoked with `T #'), mark
every displayed group in that topic subtree."
  (interactive "p")
  (let ((tid (nnus-topic-tid-at-point))
        (via-topic-prefix
         (and (> (length (this-command-keys-vector)) 1)
              (eq (aref (this-command-keys-vector) 0) ?T))))
    (if (or tid via-topic-prefix)
        (let* ((target-tid (or tid (nnus-topic--require-topic)))
               (gids (nnus-topic-subtree-gids target-tid t))
               (tbl (nnus-group-ensure-process-marks)))
          (dolist (gid gids)
            (puthash gid t tbl))
          (nnus-topic--refresh)
          (message "Marked %d group%s in topic"
                   (length gids) (if (= (length gids) 1) "" "s")))
      (nnus-group-mark-group n))))

(defun nnus-topic-unmark-topic (&optional n)
  "Remove process marks from all groups in the topic, or N groups.
When point is on a topic header line (or invoked with `T M-#'),
unmark every group in that topic subtree."
  (interactive "p")
  (let ((tid (nnus-topic-tid-at-point))
        (via-topic-prefix
         (and (> (length (this-command-keys-vector)) 1)
              (eq (aref (this-command-keys-vector) 0) ?T))))
    (if (or tid via-topic-prefix)
        (let* ((target-tid (or tid (nnus-topic--require-topic)))
               (gids (nnus-topic-subtree-gids target-tid nil)))
          (nnus-group-clear-process-marks gids)
          (nnus-topic--refresh)
          (message "Unmarked %d group%s in topic"
                   (length gids) (if (= (length gids) 1) "" "s")))
      (nnus-group-unmark-group n))))

(defun nnus-topic-kill-group (&optional arg)
  "Kill group(s) at point, or kill/delete the topic at point.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (if-let* ((tid (nnus-topic-tid-at-point)))
      (let ((gids (nnus-topic-subtree-gids tid nil)))
        (if (null gids)
            (nnus-topic-delete)
          (let* ((res (car (nnus-ipc-call
                            "group.kill"
                            (list :targets (vconcat gids)))))
                 (killed (plist-get res :killed)))
            (nnus-group-remove-killed-rows killed)
            (message "Killed %d group%s in topic"
                     (length killed)
                     (if (= (length killed) 1) "" "s")))))
    (nnus-group-kill-group arg)))

(defun nnus-topic-yank-group (&optional count)
  "Yank COUNT recently killed groups into the current topic."
  (interactive "p")
  (let* ((tid (nnus-topic--current-topic))
         (before-gids (mapcar #'nnus-group-row-gid (nnus-group-rows))))
    (nnus-group-yank-group count)
    (when tid
      (let* ((had (make-hash-table :test 'eql))
             (added nil))
        (dolist (g before-gids)
          (puthash g t had))
        (dolist (row (nnus-group-rows))
          (let ((g (nnus-group-row-gid row)))
            (unless (gethash g had)
              (push g added))))
        (when added
          (nnus-ipc-call "topic.move"
                         (list :targets (vconcat (nreverse added))
                               :to tid
                               :copy :false))
          (nnus-topic--reload tid nil))))))

(defun nnus-topic-catchup-articles (&optional arg)
  "Catch up the topic subtree at point, or the group(s) at point.
Optional prefix ARG selects groups via process/prefix rules."
  (interactive "P")
  (if-let* ((tid (nnus-topic-tid-at-point)))
      (let ((gids (nnus-topic-subtree-gids tid t)))
        (unless gids
          (user-error "Topic has no displayed groups to catch up"))
        (let ((n (nnus-group-run-catchup gids nil nil)))
          (message "Caught up %d group%s in topic"
                   n (if (= n 1) "" "s"))))
    (nnus-group-catchup-current arg)))

(defun nnus-topic-get-new-news-this-topic (&optional n)
  "Sync the topic subtree at point, or N groups starting at point.
Submits a non-blocking background `sync.now' job in `nnusd' and
updates `*nnus-group*' asynchronously as counts arrive."
  (interactive "p")
  (if-let* ((tid (nnus-topic-tid-at-point)))
      (let ((gids (nnus-topic-subtree-gids tid nil)))
        (unless gids
          (user-error "Topic has no groups to synchronize"))
        (let* ((res (car (nnus-ipc-call
                          "sync.now"
                          (list :groups (vconcat gids)))))
               (job (plist-get res :job)))
          (nnus-group-set-status (format "sync job #%d" job))
          (message "Started sync job #%d for %d group%s in topic"
                   job (length gids)
                   (if (= (length gids) 1) "" "s"))))
    (nnus-group-get-new-news-this-group n)))

;;;###autoload
(defun nnus-topic-expire-articles (&optional n)
  "Expire local articles in the topic at point, or N groups.
With prefix argument N on a group row, expire N groups; starts an
asynchronous background `expire.run' job in `nnusd'."
  (interactive "P")
  (if-let* ((tid (nnus-topic-tid-at-point)))
      (let ((gids (nnus-topic-subtree-gids tid nil)))
        (unless gids
          (user-error "Topic has no groups to expire"))
        (let* ((res (car (nnus-ipc-call
                          "expire.run"
                          (list :groups (vconcat gids)
                                :now :false
                                :compact t
                                :sync :false))))
               (job (plist-get res :job)))
          (when job
            (nnus-group-set-status (format "expire job #%d" job)))
          (message
           "Started local expiry for %d group%s in topic%s"
           (length gids)
           (if (= (length gids) 1) "" "s")
           (if job (format " (job #%d)" job) ""))))
    (nnus-group-expire-articles n)))

(defun nnus-topic--sort-by (by reverse)
  "Sort groups in the current topic by key BY (REVERSE if non-nil)."
  (let* ((key (if (symbolp by) (symbol-name by) by))
         (tid (nnus-topic--require-topic))
         (gids (and nnus-topic--member-gids
                    (gethash tid nnus-topic--member-gids))))
    (unless gids
      (user-error "Topic has no direct member groups to sort"))
    (let* ((res (car (nnus-ipc-call
                      "group.sort"
                      (list :by key
                            :reverse (if reverse t :false)
                            :targets (vconcat gids)))))
           (order (plist-get res :rows)))
      (nnus-group-apply-order order)
      (message "Sorted %d topic group%s by %s%s"
               (length gids)
               (if (= (length gids) 1) "" "s")
               key (if reverse " (reversed)" "")))))

(defun nnus-topic-sort-groups (&optional reverse)
  "Sort groups in the current topic using `nnus-group-default-sort'.
With prefix argument REVERSE, invert the sort order."
  (interactive "P")
  (nnus-topic--sort-by nnus-group-default-sort reverse))

(defun nnus-topic-sort-groups-by-alphabet (&optional reverse)
  "Sort groups in the current topic alphabetically (REVERSE prefix)."
  (interactive "P")
  (nnus-topic--sort-by "alphabet" reverse))

(defun nnus-topic-sort-groups-by-unread (&optional reverse)
  "Sort groups in the current topic by unread count (REVERSE prefix)."
  (interactive "P")
  (nnus-topic--sort-by "unread" reverse))

(defun nnus-topic-sort-groups-by-level (&optional reverse)
  "Sort groups in the current topic by level (REVERSE prefix)."
  (interactive "P")
  (nnus-topic--sort-by "level" reverse))

(defun nnus-topic-sort-groups-by-method (&optional reverse)
  "Sort groups in the current topic by method (REVERSE prefix)."
  (interactive "P")
  (nnus-topic--sort-by "method" reverse))

(defun nnus-topic-sort-groups-by-server (&optional reverse)
  "Sort groups in the current topic by server (REVERSE prefix)."
  (interactive "P")
  (nnus-topic--sort-by "method" reverse))

(defun nnus-topic-sort-groups-by-rank (&optional reverse)
  "Sort groups in the current topic by rank (REVERSE prefix)."
  (interactive "P")
  (nnus-topic--sort-by "rank" reverse))

(defun nnus-topic-list-active (&optional arg)
  "List known groups organized by topics in `*nnus-group*'.
With prefix argument ARG, refresh server active lists first."
  (interactive "P")
  (when arg
    (nnus-group-find-new-groups))
  (let* ((srv-res (car (nnus-ipc-call "server.list" nil)))
         (srows (plist-get srv-res :rows))
         (total 0))
    (when (vectorp srows)
      (dotimes (i (length srows))
        (setq total (+ total (or (aref (aref srows i) 4) 0)))))
    (let* ((max-lv (if (<= total 2000) 8 7))
           (params (list :min_level 1
                         :max_level max-lv
                         :with_desc t))
           (rows (nnus-group-query-rows params)))
      (nnus-group-set-rows
       rows
       (if (= max-lv 8) "active (topics)" "active <=7 (topics)")
       (list :params params))
      (nnus-topic--reload)
      (if (= max-lv 8)
          (message "Listed %d active groups by topic" (length rows))
        (message
         "Listed %d groups by topic (%d total; use A A to browse)"
         (length rows) total)))))

;;;; Keymap and minor mode

(defvar-keymap nnus-topic-mode-map
  :doc "Keymap for `nnus-topic-mode' in `*nnus-group*'."
  ;; Topic indentation (explicitly overriding widget TAB).
  "TAB" #'nnus-topic-indent
  "<tab>" #'nnus-topic-indent
  "M-<tab>" #'nnus-topic-unindent
  "C-M-i" #'nnus-topic-unindent
  ;; Topic-aware overrides on `*nnus-group*'.
  "RET" #'nnus-topic-select-group
  "=" #'nnus-topic-select-group
  "SPC" #'nnus-topic-read-group
  "<mouse-2>" #'nnus-mouse-pick-topic
  "#" #'nnus-topic-mark-topic
  "M-#" #'nnus-topic-unmark-topic
  "C-k" #'nnus-topic-kill-group
  "C-y" #'nnus-topic-yank-group
  "c" #'nnus-topic-catchup-articles
  "C-c C-x" #'nnus-topic-expire-articles
  "M-g" #'nnus-topic-get-new-news-this-topic
  ;; Topic management (`T' prefix) and active listing.
  "A T" #'nnus-topic-list-active
  "T n" #'nnus-topic-create-topic
  "T r" #'nnus-topic-rename
  "T DEL" #'nnus-topic-delete
  "T <delete>" #'nnus-topic-delete
  "T TAB" #'nnus-topic-indent
  "T <tab>" #'nnus-topic-indent
  "T h" #'nnus-topic-hide-topic
  "T s" #'nnus-topic-show-topic
  "T H" #'nnus-topic-toggle-display-empty-topics
  "T m" #'nnus-topic-move-group
  "T c" #'nnus-topic-copy-group
  "T D" #'nnus-topic-remove-group
  "T M" #'nnus-topic-move-matching
  "T C" #'nnus-topic-copy-matching
  "T j" #'nnus-topic-jump-to-topic
  "T M-n" #'nnus-topic-goto-next-topic
  "T M-p" #'nnus-topic-goto-previous-topic
  "T #" #'nnus-topic-mark-topic
  "T M-#" #'nnus-topic-unmark-topic
  ;; Topic-scoped group sorting (`T S *').
  "T S s" #'nnus-topic-sort-groups
  "T S a" #'nnus-topic-sort-groups-by-alphabet
  "T S u" #'nnus-topic-sort-groups-by-unread
  "T S l" #'nnus-topic-sort-groups-by-level
  "T S m" #'nnus-topic-sort-groups-by-method
  "T S e" #'nnus-topic-sort-groups-by-server
  "T S r" #'nnus-topic-sort-groups-by-rank)

(defun nnus-topic--subtree-gids-at-point ()
  "Return group IDs under the topic heading at point, or nil."
  (when-let* ((tid (nnus-topic-tid-at-point)))
    (nnus-topic-subtree-gids tid)))

;;;###autoload
(define-minor-mode nnus-topic-mode
  "Minor mode for organizing `*nnus-group*' into foldable topics."
  :lighter " Topic"
  :keymap nnus-topic-mode-map
  (unless (derived-mode-p 'nnus-group-mode)
    (setq nnus-topic-mode nil)
    (user-error "`nnus-topic-mode' can only be used in `*nnus-group*'"))
  (if nnus-topic-mode
      (progn
        (setq nnus-group-rows-formatter #'nnus-topic--format-tree
              nnus-group-topic-show-empty-handler
              #'nnus-topic-show-empty-p
              nnus-group-topic-subtree-handler
              #'nnus-topic--subtree-gids-at-point)
        (add-hook 'nnus-group-after-reload-hook
                  #'nnus-topic--reload nil t)
        (if (nnus-ipc-connected-p)
            (nnus-topic--reload)
          (nnus-topic--rebuild-indexes)
          (nnus-topic--refresh)))
    (setq nnus-group-rows-formatter nil
          nnus-group-topic-show-empty-handler nil
          nnus-group-topic-subtree-handler nil)
    (remove-hook 'nnus-group-after-reload-hook
                 #'nnus-topic--reload t)
    (nnus-topic--refresh))
  (force-mode-line-update))

(provide 'nnus-topic)
;;; nnus-topic.el ends here
