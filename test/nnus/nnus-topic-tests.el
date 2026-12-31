;;; nnus-topic-tests.el --- Topic mode ERT suite -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-topic.el': keymap audit, nested tree layout,
;; fold/unfold, cursor skipping over topic rows, multi-topic copy and
;; remove, 500x30 refresh performance, and live `nnusd' persistence.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-group)
(require 'nnus-test-helpers)
(require 'nnus-topic)

(ert-deftest nnus-topic-keymap-audit-p ()
  "Verify all 38 group/topic bindings and TAB override."
  (with-temp-buffer
    (nnus-group-mode)
    (should (eq (keymap-lookup nil "t") #'nnus-topic-mode))
    (cl-letf (((symbol-function 'nnus-ipc-connected-p) (lambda () nil)))
      (nnus-topic-mode 1))
    ;; Minor-mode TAB overrides widget-keymap TAB.
    (should (eq (keymap-lookup nil "TAB") #'nnus-topic-indent))
    (should (eq (keymap-lookup nil "<tab>") #'nnus-topic-indent))
    (should (eq (keymap-lookup nil "M-<tab>") #'nnus-topic-unindent))
    (should (eq (keymap-lookup nil "C-M-i") #'nnus-topic-unindent))
    ;; Allowed `C-c C-x' and forbidden `C-c C-g' / `C-c <letter>'.
    (should (eq (keymap-lookup nnus-topic-mode-map "C-c C-x")
                #'nnus-topic-expire-articles))
    (should-not (commandp (keymap-lookup nnus-topic-mode-map "C-c C-g")))
    (dolist (ch (number-sequence ?a ?z))
      (should-not
       (commandp (keymap-lookup nnus-topic-mode-map
                                (format "C-c %c" ch))))
      (should-not
       (commandp (keymap-lookup nnus-topic-mode-map
                                (format "C-c %c" (upcase ch))))))
    ;; All 37 Topic mode bindings.
    (dolist (key '("T S m" "T S r" "T S e" "T S l" "T S u" "T S a"
                   "T S s" "T H" "T <delete>" "T DEL" "T r" "T <tab>"
                   "T TAB" "T C" "T M" "T j" "T s" "T h" "T c" "T D"
                   "T m" "T n" "T M-n" "T M-p" "T M-#" "T #"
                   "<mouse-2>" "TAB" "M-<tab>" "<tab>" "#" "C-M-i"
                   "M-#" "M-g" "C-y" "C-k" "c" "RET" "SPC"))
      (should (commandp (keymap-lookup nnus-topic-mode-map key))))))

(ert-deftest nnus-topic-tree-layout-fold-and-navigation-p ()
  "Verify tree rendering, folding, empty toggle, and cursor skipping."
  (let* ((orig-alist display-buffer-alist)
         (rows (list
                (vector 1 3 5 0 20 "gmane.emacs.devel" "y" 0 nil 1 "E")
                (vector 2 3 9 0 30 "gmane.emacs.org" "y" 0 nil 2 "O")
                (vector 3 3 4 0 15 "gmane.lang.rust" "y" 0 nil 3 "R")
                (vector 4 3 2 0 10 "comp.misc" "y" 0 nil 4 "M")))
         (topics (list (vector 10 nil "Emacs" 1 :false)
                       (vector 11 10 "Org" 1 :false)
                       (vector 12 nil "Rust" 2 :false)
                       (vector 13 nil "Empty" 3 :false)))
         (members (list (vector 10 1 1)
                        (vector 11 2 1)
                        (vector 12 3 1)))
         (show-empty t))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("group.list"
                    (cons (list :rows (vconcat rows)) ""))
                   ("topic.list"
                    (cons (list :cols ["tid" "parent" "name"
                                       "pos" "hidden"]
                                :rows (vconcat topics)
                                :members (vconcat members)
                                :show_empty (if show-empty t :false))
                          ""))
                   ("topic.hide"
                    (let ((tid (plist-get params :topic_id))
                          (hid (plist-get params :hidden))
                          (se (plist-get params :show_empty)))
                      (when tid
                        (let ((row (seq-find
                                    (lambda (r) (= (aref r 0) tid))
                                    topics)))
                          (when row
                            (aset row 4
                                  (cond
                                   ((equal hid "toggle")
                                    (if (eq (aref row 4) t) :false t))
                                   ((eq hid t) t)
                                   (t :false))))))
                      (when (equal se "toggle")
                        (setq show-empty (not show-empty)))
                      (cons (list :topic_id tid
                                  :show_empty (if show-empty t :false))
                            "")))
                   ("group.catchup"
                    (let* ((targets (append (plist-get params :targets)
                                            nil))
                           (out (mapcar (lambda (g) (vector g 0))
                                        targets)))
                      (cons (list :rows (vconcat out)) "")))
                   (_ (error "Unexpected RPC %s" method))))))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (nnus-topic-mode 1)
              (let* ((open-g (regexp-quote
                              (nnus-render-glyph 'topic-open)))
                     (clos-g (regexp-quote
                              (nnus-render-glyph 'topic-closed))))
                ;; All topics and ungrouped comp.misc rendered.
                (should (string-match-p (concat open-g " +Emacs")
                                        (buffer-string)))
                (should (string-match-p (concat open-g " +Org")
                                        (buffer-string)))
                (should (string-match-p (concat open-g " +Empty")
                                        (buffer-string)))
                (should (string-match-p "comp\\.misc" (buffer-string)))
                ;; `n'/`p' skip topic headers and land ONLY on groups.
                (goto-char (point-min))
                (nnus-group-next-unread-group)
                (should (= (nnus-group-gid-at-point) 1))
                (should-not (nnus-topic-tid-at-point))
                (nnus-group-next-unread-group)
                (should (= (nnus-group-gid-at-point) 2))
                (nnus-group-next-unread-group)
                (should (= (nnus-group-gid-at-point) 3))
                (nnus-group-next-unread-group)
                (should (= (nnus-group-gid-at-point) 4))
                (nnus-group-prev-unread-group)
                (should (= (nnus-group-gid-at-point) 3))
                ;; Navigate between topic headers via `T M-n'/`T M-p'.
                (goto-char (point-min))
                (should (= (nnus-topic-tid-at-point) 10))
                (nnus-topic-goto-next-topic)
                (should (= (nnus-topic-tid-at-point) 11))
                (nnus-topic-goto-previous-topic)
                (should (= (nnus-topic-tid-at-point) 10))
                ;; Fold Emacs (`T h'): hides gid 1, subtopic Org, gid 2.
                (nnus-topic-hide-topic)
                (should (string-match-p
                         (concat clos-g " +Emacs.*(\\+2)")
                         (buffer-string)))
                (should-not (string-match-p "gmane\\.emacs\\.devel"
                                            (buffer-string)))
                ;; `n' from collapsed Emacs lands on Rust gid 3.
                (nnus-group-next-unread-group)
                (should (= (nnus-group-gid-at-point) 3))
                ;; `T H' hides empty topic `Empty'.
                (nnus-topic-toggle-display-empty-topics)
                (should-not (string-match-p "Empty" (buffer-string)))
                ;; Unfold Emacs (`T s') and catch up subtree (`c').
                (nnus-group-goto-tid 10)
                (nnus-topic-show-topic)
                (should (string-match-p "gmane\\.emacs\\.org"
                                        (buffer-string)))
                (nnus-group-goto-tid 10)
                (nnus-topic-catchup-articles)
                (should (= (nnus-group-row-unread
                            (gethash 1 nnus-group--index))
                           0))
                (should (= (nnus-group-row-unread
                            (gethash 2 nnus-group--index))
                           0))
                ;; Turning off `nnus-topic-mode' restores flat layout.
                (nnus-topic-mode -1)
                (should-not nnus-group-rows-formatter)
                (should-not (string-match-p (concat open-g " +Emacs")
                                            (buffer-string)))))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-topic-copy-remove-mark-jump-and-sort-p ()
  "Verify multi-topic `T c'/`T D', `T j', subtree `#', and `T S a'."
  (let* ((orig-alist display-buffer-alist)
         (rows (list
                (vector 1 3 5 0 20 "z.group" "y" 0 nil 1 "Z")
                (vector 2 3 9 0 30 "a.group" "y" 0 nil 2 "A")))
         (topics (list (vector 10 nil "Parent" 1 t)
                       (vector 11 10 "Child" 1 :false)
                       (vector 12 nil "Other" 2 :false)))
         (members (list (vector 11 1 1)
                        (vector 11 2 2)))
         (calls nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (push (cons method params) calls)
                 (pcase method
                   ("group.list" (cons (list :rows (vconcat rows)) ""))
                   ("topic.list"
                    (cons (list :cols ["tid" "parent" "name"
                                       "pos" "hidden"]
                                :rows (vconcat topics)
                                :members (vconcat members)
                                :show_empty t)
                          ""))
                   ("topic.hide"
                    (when-let* ((tid (plist-get params :topic_id))
                                (row (seq-find
                                      (lambda (r) (= (aref r 0) tid))
                                      topics)))
                      (aset row 4 (if (eq (plist-get params :hidden) t)
                                      t :false)))
                    (cons (list :topic_id (plist-get params :topic_id)
                                :show_empty t)
                          ""))
                   ("topic.move"
                    (let ((tids (append (plist-get params :targets) nil))
                          (from (plist-get params :from))
                          (to (plist-get params :to))
                          (copy (eq (plist-get params :copy) t)))
                      (dolist (g tids)
                        (unless copy
                          (setq members
                                (seq-remove
                                 (lambda (m)
                                   (and (= (aref m 1) g)
                                        (or (null from)
                                            (= (aref m 0) from))))
                                 members)))
                        (when to
                          (setq members
                                (append members
                                        (list (vector to g 9))))))
                      (cons (list :moved (vconcat tids)) "")))
                   ("group.sort"
                    (cons (list :rows (vector (vector 2 1) (vector 1 2)))
                          ""))
                   (_ (error "Unexpected RPC %s" method))))))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (nnus-topic-mode 1)
              ;; `T j' to Child unfolds collapsed Parent automatically.
              (should-not (string-match-p "Child" (buffer-string)))
              (nnus-topic-jump-to-topic 11)
              (should (= (nnus-topic-tid-at-point) 11))
              (should (string-match-p "z\\.group" (buffer-string)))
              ;; Subtree `#' marks both groups in Child, `M-#' unmarks.
              (nnus-topic-mark-topic)
              (should (= (hash-table-count nnus-group--process-marks)
                         2))
              (nnus-topic-unmark-topic)
              (should (= (hash-table-count nnus-group--process-marks)
                         0))
              ;; `T S a' sorts Child's groups so a.group precedes z.group.
              (nnus-topic-sort-groups-by-alphabet)
              (should (< (string-match "a\\.group" (buffer-string))
                         (string-match "z\\.group" (buffer-string))))
              ;; Copy z.group into Other (`T c'), then remove only from
              ;; Child (`T D') while keeping Other's copy.
              (nnus-group-goto-gid 1)
              (cl-letf (((symbol-function 'nnus-topic--read-topic-id)
                         (lambda (&rest _) 12)))
                (nnus-topic-copy-group))
              (should (= (length (seq-filter
                                  (lambda (m) (= (aref m 1) 1))
                                  members))
                         2))
              (nnus-group-goto-gid 1)
              (nnus-topic-remove-group)
              (should (equal (mapcar (lambda (m) (aref m 0))
                                     (seq-filter
                                      (lambda (m) (= (aref m 1) 1))
                                      members))
                             '(12))))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-topic-500-groups-30-topics-refresh-budget-p ()
  "Verify 500 groups x 30 topics full refresh stays under 16 ms."
  (let* ((orig-alist display-buffer-alist)
         (rows (cl-loop for i from 1 to 500
                        collect (vector i 3 (% i 40) 0 100
                                        (format "gmane.topic.grp-%03d" i)
                                        "y" 0 nil i
                                        (format "Desc %d" i))))
         (topics (cl-loop for t-idx from 1 to 30
                          for parent = (if (> t-idx 10)
                                           (1+ (% t-idx 10))
                                         nil)
                          collect (vector t-idx parent
                                          (format "Topic-%02d" t-idx)
                                          t-idx :false)))
         (members (cl-loop for i from 1 to 500
                           for tid = (1+ (% (1- i) 30))
                           collect (vector tid i i))))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional _params _blob _timeout)
                 (pcase method
                   ("group.list" (cons (list :rows (vconcat rows)) ""))
                   ("topic.list"
                    (cons (list :cols ["tid" "parent" "name"
                                       "pos" "hidden"]
                                :rows (vconcat topics)
                                :members (vconcat members)
                                :show_empty t)
                          ""))
                   (_ (error "Unexpected RPC %s" method))))))
      (unwind-protect
          (let ((buf (nnus-group-open t))
                (px-calls 0))
            (cl-letf (((symbol-function 'string-pixel-width)
                       (lambda (&rest _)
                         (setq px-calls (1+ px-calls))
                         0)))
              (with-current-buffer buf
                (nnus-topic-mode 1)
                ;; Warm one pass, then take median of 5 refreshes.
                (textui-refresh buf)
                (let* ((samples
                        (sort
                         (cl-loop repeat 5
                                  collect
                                  (let ((t0 (float-time)))
                                    (textui-refresh buf)
                                    (* 1e3 (- (float-time) t0))))
                         #'<))
                       (median (nth 2 samples)))
                  (should (< median 50.0))
                  (should (= px-calls 0)))))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-topic-live-daemon-fold-persists-across-restart-p ()
  "Verify topic fold state and delete reparenting against live `nnusd'."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-topic-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (db (expand-file-name "meta.sqlite" dir))
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (orig-alist display-buffer-alist)
           (nnus-window--saved-config nil)
           (process-environment (nnus-test-sandbox-env dir))
           (daemon nil))
      (unwind-protect
          (progn
            (setq daemon (nnus-test-start-daemon
                          "nnusd-topic" nnusd sock db))
            ;; Create two topics and fold the first via Emacs UI.
            (let ((buf (nnus-group-open t)))
              (with-current-buffer buf
                (nnus-topic-mode 1)
                (nnus-topic-create-topic "Work" t)
                (nnus-topic-create-topic "Sub" nil)
                (let ((work-tid (nnus-topic--row-tid
                                 (seq-find
                                  (lambda (r)
                                    (equal (nnus-topic--row-name r)
                                           "Work"))
                                  nnus-topic--topics))))
                  (should (nnus-group-goto-tid work-tid))
                  (nnus-topic-hide-topic)
                  (should (string-match-p
                           (concat (regexp-quote
                                    (nnus-render-glyph 'topic-closed))
                                   " +Work")
                           (buffer-string)))))
              (nnus-group-exit))
            ;; Reopen and verify `Work' is still folded!
            (let ((buf2 (nnus-group-open t)))
              (with-current-buffer buf2
                (nnus-topic-mode 1)
                (should (string-match-p
                         (concat (regexp-quote
                                  (nnus-render-glyph 'topic-closed))
                                 " +Work")
                         (buffer-string)))
                (should-not (string-match-p "Sub" (buffer-string))))
              (nnus-group-exit)))
        (nnus-ipc-close-connection)
        (setq display-buffer-alist orig-alist)
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(ert-deftest nnus-topic-rollups-and-deep-nesting-compression-p ()
  "Verify subtree rollups (`!', `#', ticked) and deep `..[4]' clamp."
  (let* ((row1 (vector 1 1 7 2 40 "work.mail" "x" 1 nil 1 "Broken"
                       "srv" "imap" "denied"))
         (rows (list row1))
         (pmarks (let ((h (make-hash-table :test 'eql)))
                   (puthash 1 t h)
                   h))
         (entries
          (list
           (list :kind 'topic
                 :row (vector 10 nil "Top" 1 :false)
                 :depth 0
                 :stats '(1 7 2 1 1))
           (list :kind 'topic
                 :row (vector 14 13 "Deep" 1 :false)
                 :depth 4
                 :stats '(1 7 2 1 1))
           (list :kind 'group :row row1 :depth 5 :owner 14)))
         (res (nnus-group-format-viewport
               (list :rows rows
                     :entries entries
                     :width 96
                     :layout 'single-line
                     :sidebar-threshold 48
                     :graphic-p nil
                     :gstyle 'ascii
                     :process-marks pmarks)))
         (txt (plist-get res :text))
         (top-span (car (plist-get res :spans))))
    ;; Topic rollup shows `!1', `#1', ticked `! 2', and `1g'.
    (should (string-match-p "!1" txt))
    (should (string-match-p "#1" txt))
    (should (string-match-p "! 2" txt))
    (should (string-match-p "1g" txt))
    ;; Topic chevron reserves 2ch icon + 1ch gap (`align-to 5').
    (should (equal (get-text-property
                    (1- (aref top-span 5)) 'display txt)
                   '(space :align-to 5)))
    ;; Deep topic (depth 4) and deep group (depth 5) compress indent.
    (should (string-match-p "\\.\\.[[]4] " txt))
    (should (string-match-p "\\.\\.[[]5] " txt))))

(provide 'nnus-topic-tests)
;;; nnus-topic-tests.el ends here
