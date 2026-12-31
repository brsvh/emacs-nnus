;;; nnus-category.el --- Declarative Agent category buffer for nnus -*- lexical-binding: t; -*-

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
;; along with nnus.  If not, see <https://www.gnu.org/licenses/>.

;;; Commentary:

;; Major mode (`nnus-category-mode') and TextUI block-widget buffer
;; (`*nnus-category*') for viewing and editing declarative `[agent]'
;; category fetch and local-expiry policies persisted in `config.toml'
;; via the `nnusd' `agent.policy' RPC.
;;
;; Depends one-way on `nnus-agent' for shared plugged-state and
;; covered-server updates without any cross-file private references.

;;; Code:

(require 'cl-lib)
(require 'nnus-agent)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

;;;; Constants and Buffer-Local Category State

(defconst nnus-category-buffer-name "*nnus-category*"
  "Name of the nnus declarative Agent category buffer.")

(defvar-local nnus-category--rows nil
  "Cached vector of Agent category plists shown in `*nnus-category*'.")

;;;; `*nnus-category*' Rendering and Anchors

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

(defun nnus-category--column-plan (width)
  "Return responsive column widths plist for category table at WIDTH.
Guarantees every rendered column ends strictly within `(1- WIDTH)'."
  (let* ((w (max 12 (or width 80)))
         (avail (max 8 (1- w))))
    (cond
     ((>= avail 72)
      (list :avail avail :name-w 14
            :fetch-col 18 :fetch-w 20
            :exp-col 40 :exp-w 20
            :grp-col 62 :grp-w (max 6 (- avail 62))))
     ((>= avail 50)
      (list :avail avail :name-w 13
            :fetch-col 17 :fetch-w 16
            :exp-col 35 :exp-w (max 8 (- avail 35))))
     ((>= avail 30)
      (list :avail avail :name-w 12
            :fetch-col 16 :fetch-w (max 8 (- avail 16))))
     (t
      (list :avail avail :name-w (max 4 (- avail 2)))))))

(defun nnus-category--format-row (cat width)
  "Format category plist CAT into a single aligned line for WIDTH."
  (let* ((plan (nnus-category--column-plan width))
         (name (or (plist-get cat :name) "default"))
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
         (parts (list "  "
                      (nnus-render-fit-width
                       name (plist-get plan :name-w)))))
    (when-let* ((fc (plist-get plan :fetch-col)))
      (setq parts (nconc parts
                         (list (nnus-render-align-spacer fc)
                               (nnus-render-fit-width
                                fetch-s (plist-get plan :fetch-w))))))
    (when-let* ((ec (plist-get plan :exp-col)))
      (setq parts (nconc parts
                         (list (nnus-render-align-spacer ec)
                               (nnus-render-fit-width
                                exp-s (plist-get plan :exp-w))))))
    (when-let* ((gc (plist-get plan :grp-col)))
      (setq parts (nconc parts
                         (list (nnus-render-align-spacer gc)
                               (nnus-render-fit-width
                                gtext (plist-get plan :grp-w))))))
    (propertize (apply #'concat parts)
                'nnus-category name
                'face (if (equal name "default")
                          'nnus-group-empty
                        'nnus-group-unread))))

(defun nnus-category--rows-layout (widget width)
  "Return rendered lines for the `*nnus-category*' block WIDGET at WIDTH."
  (let* ((rows (widget-get widget :rows))
         (w (max 12 (or width 80)))
         (plan (nnus-category--column-plan w)))
    (if (or (null rows) (= (length rows) 0))
        (propertize
         (concat "  "
                 (nnus-render-fit-width
                  "(no Agent categories)"
                  (max 4 (- (plist-get plan :avail) 2)))
                 "\n")
         'face 'nnus-group-empty)
      (let* ((hparts (list "  "
                           (nnus-render-fit-width
                            "Category" (plist-get plan :name-w))))
             (fc (plist-get plan :fetch-col))
             (ec (plist-get plan :exp-col))
             (gc (plist-get plan :grp-col)))
        (when fc
          (setq hparts (nconc hparts
                              (list (nnus-render-align-spacer fc)
                                    (nnus-render-fit-width
                                     "Fetch" (plist-get plan :fetch-w))))))
        (when ec
          (setq hparts (nconc hparts
                              (list (nnus-render-align-spacer ec)
                                    (nnus-render-fit-width
                                     "Expiry" (plist-get plan :exp-w))))))
        (when gc
          (setq hparts (nconc hparts
                              (list (nnus-render-align-spacer gc)
                                    (nnus-render-fit-width
                                     "Groups" (plist-get plan :grp-w))))))
        (let* ((hdr (propertize (concat (apply #'concat hparts) "\n")
                                'face 'nnus-ui-muted))
               (body (mapconcat
                      (lambda (cat) (nnus-category--format-row cat w))
                      (if (vectorp rows) (append rows nil) rows)
                      "\n")))
          (concat hdr body "\n"))))))

(define-widget 'nnus-category-rows 'default
  "Top-level block widget rendering `*nnus-category*' rows."
  :textui-layout #'nnus-category--rows-layout
  :textui-attach #'nnus-window-block-attach)

(defun nnus-category--header ()
  "Build the classic header string for `*nnus-category*'."
  (let* ((status (if nnus-plugged "plugged" "UNPLUGGED"))
         (covered (nnus-agent-covered-servers))
         (cov (if covered
                  (string-join covered ", ")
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
         (covered (nnus-agent-covered-servers))
         (cov (if covered
                  (format "covered: %s" (string-join covered ", "))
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

;;;; Interactive `*nnus-category*' Commands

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

;;;; Keymap and Major Mode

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

(provide 'nnus-category)
;;; nnus-category.el ends here
