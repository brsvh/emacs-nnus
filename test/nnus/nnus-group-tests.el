;;; nnus-group-tests.el --- Group buffer ERT suite -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-group.el': keymap audit, pure-cursor
;; navigation, composable group-set listing operations, event-driven
;; count patching, performance budgets, and live `nnusd' integration.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-group)
(require 'nnus-test-helpers)

(defun nnus-group-test--sample-rows ()
  "Return a deterministic list of synthetic group rows."
  (list
   (vector 1 3 5 0 20 "comp.lang.rust" "y" 0 nil 0 "Rust discussion")
   (vector 2 2 0 1 10 "gnu.emacs.devel" "y" 0 nil 1 "Emacs dev")
   (vector 3 1 12 0 40 "gnu.emacs.help" "y" 0 nil 2 "Emacs help")
   (vector 4 3 8 0 30 "comp.security.ssh" "m" 0 nil 3 "SSH talk")
   (vector 5 8 0 0 0 "alt.zombie.test" "n" 0 nil 4 "Zombie group")
   (vector 6 9 0 0 0 "alt.killed.test" "x" 0 nil 5 "Killed group")))

(defun nnus-group-test--fake-call (rows)
  "Return a stub for `nnus-ipc-call' answering `group.list' from ROWS."
  (lambda (method &optional params _blob _timeout)
    (pcase method
      ("group.list"
       (let* ((min-lvl (or (plist-get params :min_level) 1))
              (max-lvl (or (plist-get params :max_level) 5))
              (unread-only (eq (plist-get params :unread_only) t))
              (ticked-only (eq (plist-get params :ticked_only) t))
              (dormant-only (eq (plist-get params :dormant_only) t))
              (filtered
               (cl-loop for r in rows
                        for lvl = (aref r 1)
                        for unr = (aref r 2)
                        for tck = (aref r 3)
                        when (and (>= lvl min-lvl)
                                  (<= lvl max-lvl)
                                  (or (not unread-only) (> unr 0))
                                  (or (not ticked-only) (> tck 0))
                                  (or (not dormant-only) (= (aref r 0) 2)))
                        collect (copy-sequence r))))
         (cons (list :rows (vconcat filtered)) "")))
      ("group.describe"
       (cons (list :rows (vector (vector 1 "Fresh Rust desc" 100))) ""))
      ("sync.now"
       (cons (list :job 7) ""))
      (_ (error "Unexpected RPC %s" method)))))

(ert-deftest nnus-group-keymap-audit-p ()
  "Verify all group bindings, overrides, and forbidden keys."
  (with-temp-buffer
    (nnus-group-mode)
    ;; Key overrides over special-mode-map.
    (should (eq (keymap-lookup nil "g") #'nnus-group-get-new-news))
    (should-not (eq (keymap-lookup nil "g") #'revert-buffer))
    (should (eq (keymap-lookup nil "q") #'nnus-group-exit))
    (should (eq (keymap-lookup nil "h") #'undefined))
    (should (eq (keymap-lookup nil "M-u") #'undefined))
    ;; Forbidden `C-c C-g' and `C-c <letter>'.
    (should-not (keymap-lookup nnus-group-mode-map "C-c C-g"))
    (dolist (ch (number-sequence ?a ?z))
      (should-not
       (keymap-lookup nnus-group-mode-map (format "C-c %c" ch)))
      (should-not
       (keymap-lookup nnus-group-mode-map
                      (format "C-c %c" (upcase ch)))))
    ;; Core single/prefix/navigation/listing/help/sync/session bindings.
    (dolist (key '("C-c C-b" "C-c TAB" "C-c C-l" "C-c M-g"
                   "C-c C-M-a" "C-c C-a" "C-c C-d" "C-c C-s"
                   "M-i" "M-d" "M-g" "M-p" "M-n" "M-c" "M-#" "M-&"
                   "#" "," "-" "." "<" ">" "?" "H v" "H d"
                   "L" "N" "P" "Q" "R" "V" "c" "C" "g" "j" "l"
                   "n" "p" "q" "s" "u" "U" "z" "DEL" "<delete>"
                   "C-k" "C-w" "C-y" "C-x C-t"
                   "S t" "S s" "S l" "S k" "S w" "S y" "S z" "S C-k"
                   "M m" "M u" "M U" "M b" "M r" "M w"
                   "G S a" "G S n" "G S u" "G S l" "G S m"
                   "G S r" "G S s" "G R"
                   "G m" "G r" "G DEL" "G <delete>" "G x"
                   "G P a" "G P n" "G P u" "G P l" "G P m"
                   "G P r" "G P s"
                   "A !" "A ?" "A l" "A M" "A m" "A d" "A a"
                   "A u" "A s" "A z" "A k"))
      (should (commandp (keymap-lookup nil key))))
    (dotimes (d 10)
      (should (eq (keymap-lookup nil (number-to-string d))
                  #'digit-argument)))
    ;; Composable 33 set-operation bindings (`A p', `A f', `A /').
    (dolist (op '("p" "f" "/"))
      (dolist (sub '("!" "?" "c" "l" "M" "m" "A" "u" "s" "z" "k"))
        (should (commandp
                 (keymap-lookup nil (format "A %s %s" op sub))))))
    (should (eq (keymap-lookup nnus-group-mode-map "<follow-link>")
                'mouse-face))
    (should (eq (keymap-lookup nnus-group-mode-map "<mouse-2>")
                #'nnus-mouse-pick-group))))

(ert-deftest nnus-group-pure-cursor-navigation-p ()
  "Verify navigation moves point cleanly without opening summary."
  (let* ((rows (nnus-group-test--sample-rows))
         (orig-alist display-buffer-alist)
         (nnus-window--saved-config nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection) #'ignore)
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows)))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (should (eql (nnus-group-gid-at-point) 1))
              (nnus-group-next-group 1)
              (should (eql (nnus-group-gid-at-point) 2))
              (nnus-group-prev-group 1)
              (should (eql (nnus-group-gid-at-point) 1))
              ;; `n' skips read group 2 and lands on unread group 3.
              (nnus-group-next-unread-group 1)
              (should (eql (nnus-group-gid-at-point) 3))
              ;; `p' goes back to unread group 1.
              (nnus-group-prev-unread-group 1)
              (should (eql (nnus-group-gid-at-point) 1))
              ;; `M-n' jumps to next unread at same level (3 -> gid 4).
              (nnus-group-next-unread-group-same-level 1)
              (should (eql (nnus-group-gid-at-point) 4))
              (nnus-group-prev-unread-group-same-level 1)
              (should (eql (nnus-group-gid-at-point) 1))
              ;; `,' goes to lowest level unread (level 1 -> gid 3).
              (nnus-group-best-unread-group)
              (should (eql (nnus-group-gid-at-point) 3))
              ;; `.' goes to first unread (gid 1).
              (nnus-group-first-unread-group)
              (should (eql (nnus-group-gid-at-point) 1))
              ;; `j' jumps to zombie group and adds it to buffer.
              (nnus-group-jump-to-group "alt.zombie.test")
              (should (eql (nnus-group-gid-at-point) 5))
              ;; No summary buffer was opened.
              (should-not (get-buffer "*nnus-summary*")))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-composable-listings-and-events-p ()
  "Verify listing commands, set combiners, and `group.counts' patching."
  (let* ((rows (nnus-group-test--sample-rows))
         (orig-alist display-buffer-alist)
         (nnus-window--saved-config nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection) #'ignore)
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows)))
      (unwind-protect
          (let ((buf (nnus-group-open)))
            (with-current-buffer buf
              ;; Default unread listing has gids 1, 3, 4.
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(1 3 4)))
              ;; `L' lists all <=5 (gids 1, 2, 3, 4).
              (nnus-group-list-all-groups)
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(1 2 3 4)))
              ;; `A z' lists zombies (gid 5), `A k' lists killed (6).
              (nnus-group-list-zombies)
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(5)))
              (nnus-group-list-killed)
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(6)))
              ;; `A !' lists ticked (gid 2), `A ?' lists dormant (2).
              (nnus-group-list-ticked)
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(2)))
              (nnus-group-list-dormant)
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(2)))
              ;; Composable plus (`A p z'), limit (`A / !'), flush.
              (nnus-group-list-groups)
              (let ((next (nnus-group--combine-rows
                           'plus (nnus-group--subkey-query ?z))))
                (nnus-group-set-rows next "plus:z"))
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(1 3 4 5)))
              (let ((next (nnus-group--combine-rows
                           'flush (nnus-group--subkey-query ?z))))
                (nnus-group-set-rows next "flush:z"))
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(1 3 4)))
              ;; `group.counts' event updates row vector in O(1).
              (nnus-group--handle-event
               "group.counts"
               (list :rows (vector (vector 1 99 2 150))))
              (let ((r1 (gethash 1 nnus-group--index)))
                (should (= (nnus-group-row-unread r1) 99))
                (should (= (nnus-group-row-ticked r1) 2))
                (should (= (nnus-group-row-total r1) 150)))
              ;; `C-c C-d' updates description.
              (nnus-group-goto-gid 1)
              (nnus-group-describe-group)
              (should (equal (nnus-group-row-desc
                              (gethash 1 nnus-group--index))
                             "Fresh Rust desc")))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-100-rows-refresh-budget-p ()
  "Verify 100-group `textui-refresh' completes cleanly within budget."
  (let* ((rows (cl-loop for i from 1 to 100
                        collect
                        (vector i 3 (% i 17) (% i 5) (+ 50 i)
                                (format "comp.example.group.%03d" i)
                                "y" 0 nil i
                                (format "Description %03d" i))))
         (orig-alist display-buffer-alist)
         (nnus-window--saved-config nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection) #'ignore)
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows)))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (should (= (length nnus-group--rows) 100))
              (let ((t0 (float-time)))
                (textui-refresh buf)
                (let ((ms (* 1e3 (- (float-time) t0))))
                  (should (< ms 50.0)))))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-live-daemon-open-and-quit-p ()
  "Verify `nnus' connects to live `nnusd', renders, and restores."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-grp-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (db (expand-file-name "meta.sqlite" dir))
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (orig-alist display-buffer-alist)
           (nnus-window--saved-config nil)
           (orig-buf (generate-new-buffer " *nnus-grp-orig*"))
           (process-environment (nnus-test-sandbox-env dir))
           (daemon nil))
      (unwind-protect
          (progn
            (setq daemon (nnus-test-start-daemon
                          "nnusd-grp" nnusd sock db))
            (delete-other-windows)
            (switch-to-buffer orig-buf)
            (let ((buf (nnus)))
              (should (buffer-live-p buf))
              (should (eq (current-buffer) buf))
              (should (derived-mode-p 'nnus-group-mode))
              (nnus-group-exit)
              (should-not (buffer-live-p buf))
              (should (eq (current-buffer) orig-buf))))
        (nnus-ipc-close-connection)
        (setq display-buffer-alist orig-alist)
        (when (buffer-live-p orig-buf)
          (kill-buffer orig-buf))
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(ert-deftest nnus-group-process-marks-and-management-commands-p ()
  "Verify process marks, level toggle, kill/yank, sort, and catch-up."
  (let* ((rows (nnus-group-test--sample-rows))
         (orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (kill-ring nil)
         (calls nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection) #'ignore)
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (push (cons method params) calls)
                 (pcase method
                   ("group.list"
                    (funcall (nnus-group-test--fake-call rows)
                             method params))
                   ("group.level"
                    (let* ((targets (append (plist-get params :targets)
                                            nil))
                           (toggle (plist-get params :toggle))
                           (lv (plist-get params :level))
                           (out nil))
                      (dolist (gid targets)
                        (when-let* ((r (seq-find
                                        (lambda (x) (= (aref x 0) gid))
                                        rows)))
                          (let ((nlv (if toggle
                                         (if (<= (aref r 1) 5) 6 3)
                                       lv)))
                            (aset r 1 nlv)
                            (push (vector gid nlv) out))))
                      (cons (list :rows (vconcat (nreverse out))) "")))
                   ("group.kill"
                    (let* ((targets (append (plist-get params :targets)
                                            nil))
                           (batch nil))
                      (dolist (gid targets)
                        (when-let* ((r (seq-find
                                        (lambda (x) (= (aref x 0) gid))
                                        rows)))
                          (push (cons gid (aref r 1)) batch)
                          (aset r 1 9)))
                      (push (nreverse batch) kill-ring)
                      (cons (list :killed (vconcat targets)) "")))
                   ("group.yank"
                    (let ((batch (pop kill-ring))
                          (out nil))
                      (dolist (pair batch)
                        (when-let* ((r (seq-find
                                        (lambda (x)
                                          (= (aref x 0) (car pair)))
                                        rows)))
                          (aset r 1 (cdr pair))
                          (push (vector (car pair) (cdr pair) 1) out)))
                      (cons (list :rows (vconcat (nreverse out))) "")))
                   ("group.move"
                    (cons (list :rows
                                (vector (vector 2 1)
                                        (vector 1 2)
                                        (vector 3 3)
                                        (vector 4 4)))
                          ""))
                   ("group.sort"
                    (cons (list :rows
                                (vector (vector 1 1)
                                        (vector 4 2)
                                        (vector 2 3)
                                        (vector 3 4)))
                          ""))
                   ("group.catchup"
                    (let* ((targets (append (plist-get params :targets)
                                            nil))
                           (all (eq (plist-get params :all) t))
                           (clear (eq (plist-get params :clear) t))
                           (out nil))
                      (dolist (gid targets)
                        (let ((u (cond (clear 10)
                                       (all 0)
                                       (t 1))))
                          (push (vector gid u) out)))
                      (cons (list :rows (vconcat (nreverse out))) "")))
                   (_ (error "Unexpected RPC %s" method))))))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              ;; Process mark gid 1 and gid 2 (`#').
              (nnus-group-mark-group 2)
              (should (= (hash-table-count nnus-group--process-marks)
                         2))
              (should (string-match-p "#" (buffer-string)))
              ;; Toggle subscription on marked groups (`u').
              (nnus-group-toggle-subscription-at-point)
              (should (= (hash-table-count nnus-group--process-marks)
                         0))
              (should (= (nnus-group-row-level
                          (gethash 1 nnus-group--index))
                         6))
              ;; Kill gid 3 (`C-k') and yank before gid 1 (`C-y').
              (nnus-group-goto-gid 3)
              (nnus-group-kill-group)
              (should-not (gethash 3 nnus-group--index))
              (nnus-group-goto-gid 1)
              (nnus-group-yank-group 1)
              (should (= (nnus-group-row-gid (car nnus-group--rows))
                         3))
              ;; Transpose (`C-x C-t') and sort (`G S a').
              (nnus-group-goto-gid 2)
              (nnus-group-transpose-groups 1)
              (should (= (nnus-group-row-gid (car nnus-group--rows))
                         2))
              (nnus-group-sort-groups-by-alphabet)
              (should (equal (mapcar #'nnus-group-row-gid
                                     nnus-group--rows)
                             '(1 4 2 3)))
              ;; Catch-up `c', `C', and clear `M-c'.
              (nnus-group-goto-gid 1)
              (nnus-group-catchup-current)
              (should (= (nnus-group-row-unread
                          (gethash 1 nnus-group--index))
                         1))
              (nnus-group-catchup-current-all)
              (should (= (nnus-group-row-unread
                          (gethash 1 nnus-group--index))
                         0))
              (nnus-group-clear-data)
              (should (= (nnus-group-row-unread
                          (gethash 1 nnus-group--index))
                         10)))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-anchor-and-description-event-p ()
  "Verify `group.descriptions' updates in place without drifting point."
  (let* ((orig-alist display-buffer-alist)
         (nnus-group-show-descriptions t)
         (rows (list (vector 1 3 5 0 10 "comp.lang.c" "y" 0 nil 1 nil)
                     (vector 2 3 2 0 10 "comp.lang.rust"
                             "y" 0 nil 2 nil)
                     (vector 3 3 1 0 10 "gmane.emacs.devel"
                             "m" 0 nil 3 nil))))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (_m &optional _p _b _t)
                 (cons (list :rows (vconcat rows)) ""))))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (should (nnus-group-goto-gid 2))
              (nnus-group--handle-event
               "group.descriptions"
               '(:server_id 1 :rows [[1 "C language" 1700000001]
                                     [2 "Rust systems" 1700000001]]))
              (nnus-window-refresh-preserving-anchor buf)
              (should (= (nnus-group-gid-at-point) 2))
              (should (equal (nnus-group-row-desc
                              (gethash 2 nnus-group--index))
                             "Rust systems")))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-make-rss-group-async-p ()
  "Verify `G R' dispatches `feed.add' asynchronously without blocking."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (rows (nnus-group-test--sample-rows))
         (async-calls nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (method &optional params callback _err-cb _blob)
                 (push (list method params) async-calls)
                 (pcase method
                   ("feed.add"
                    (funcall
                     callback
                     (list :group_id 99
                           :name (or (plist-get params :name)
                                     "Example Feed")
                           :url (plist-get params :url)
                           :job 42)
                     ""))
                   ("group.list"
                    (funcall
                     callback
                     (list :rows
                           (vconcat
                            (append
                             rows
                             (list (vector 99 3 4 0 4
                                           "Example Feed" nil 2
                                           nil 99 "Desc")))))
                     ""))))))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (should-error (nnus-group-make-rss-group "   ")
                            :type 'user-error)
              (let ((t0 (float-time)))
                (nnus-group-make-rss-group
                 "https://planet.emacslife.com/atom.xml")
                (should (< (- (float-time) t0) 0.03)))
              (should (assoc "feed.add" async-calls))
              (should (equal (plist-get
                              (cadr (assoc "feed.add" async-calls))
                              :sync)
                             :false))
              (should-not (plist-get
                           (cadr (assoc "feed.add" async-calls))
                           :name))
              (should (gethash 99 nnus-group--index))
              ;; Explicit name via `C-u G R'.
              (setq async-calls nil)
              (nnus-group-make-rss-group
               "https://example.org/rss.xml" "my.rss")
              (should (equal (plist-get
                              (cadr (assoc "feed.add" async-calls))
                              :name)
                             "my.rss"))
              ;; `job.state' done for `feed-poll' schedules off-stack
              ;; async reload (never calls sync `nnus-ipc-call').
              (setq async-calls nil)
              (nnus-group--handle-event
               "job.state"
               '(:job 42 :kind "feed-poll" :state "done" :count 4))
              (accept-process-output nil 0.02)
              (should (assoc "group.list" async-calls)))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-make-rss-group-live-daemon-p ()
  "End-to-end `G R' test against a live `nnusd' with a local Atom file."
  (let ((nnusd (nnus-test-find-nnusd)))
    (skip-unless nnusd)
    (let* ((dir (make-temp-file "nnus-el-feed-" t))
           (db (expand-file-name "meta.sqlite" dir))
           (sock (expand-file-name "nnusd.sock" dir))
           (atom (expand-file-name "live.atom" dir))
           (process-environment (nnus-test-sandbox-env dir))
           (nnus-ipc-socket-file sock)
           (orig-alist display-buffer-alist)
           (nnus-window--saved-config nil)
           (daemon nil))
      (with-temp-file atom
        (insert
         "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n"
         "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n"
         "  <title>Emacs Live Atom</title>\n"
         "  <id>urn:uuid:el-live-atom</id>\n"
         "  <updated>2026-01-01T00:00:00Z</updated>\n"
         "  <entry>\n"
         "    <title>Live Feed Entry</title>\n"
         "    <id>el-guid-1</id>\n"
         "    <updated>2026-01-01T01:00:00Z</updated>\n"
         "    <content type=\"html\">&lt;p&gt;Hello&lt;/p&gt;</content>\n"
         "  </entry>\n"
         "</feed>\n"))
      (unwind-protect
          (progn
            (setq daemon (nnus-test-start-daemon
                          "nnus-feed-live" nnusd sock db))
            (let ((buf (nnus-group-open t)))
              (with-current-buffer buf
                (let ((t0 (float-time)))
                  (nnus-group-make-rss-group
                   (concat "file://" atom))
                  (should (< (- (float-time) t0) 0.03)))
                ;; Wait up to 3s for async `feed.add' + `feed-poll'.
                (let ((deadline (+ (float-time) 3.0)))
                  (while (and (< (float-time) deadline)
                              (not (cl-some
                                    (lambda (r)
                                      (and (equal
                                            (nnus-group-row-name r)
                                            "Emacs Live Atom")
                                           (= (nnus-group-row-unread r)
                                              1)))
                                    nnus-group--rows)))
                    (accept-process-output nil 0.02)))
                (should (cl-some
                         (lambda (r)
                           (and (equal (nnus-group-row-name r)
                                       "Emacs Live Atom")
                                (= (nnus-group-row-unread r) 1)))
                         nnus-group--rows)))
              (nnus-window-quit t)))
        (nnus-ipc-close-connection)
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(ert-deftest nnus-group-writable-lifecycle-async-p ()
  "Verify `G m', `G r', `G DEL', and `G x' dispatch asynchronously."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (rows (nnus-group-test--sample-rows))
         (async-calls nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (method &optional params callback _err-cb _blob)
                 (push (list method params) async-calls)
                 (pcase method
                   ("group.create"
                    (funcall callback
                             (list :group_id 88
                                   :server (plist-get params :server)
                                   :name (plist-get params :name)
                                   :kind 1 :level 3)
                             ""))
                   ("group.rename"
                    (funcall callback
                             (list :group_id (plist-get params :group_id)
                                   :old_name "comp.lang.rust"
                                   :name (plist-get params :new_name))
                             ""))
                   ("group.delete"
                    (funcall callback
                             (list :group_id (plist-get params :group_id)
                                   :deleted t :cleared_oplog 0)
                             ""))
                   ("group.expunge"
                    (funcall callback
                             (list :group_id (plist-get params :group_id)
                                   :expunged 0 :job 51)
                             ""))
                   ("group.list"
                    (funcall callback
                             (list :rows (vconcat rows)) ""))))))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              ;; `G m'
              (nnus-group-make-group "archive.2026" "local" 2)
              (let ((c (cadr (assoc "group.create" async-calls))))
                (should (equal (plist-get c :server) "local"))
                (should (equal (plist-get c :name) "archive.2026"))
                (should (= (plist-get c :level) 2)))
              ;; `G r'
              (setq async-calls nil)
              (nnus-group-goto-gid 1)
              (nnus-group-rename-group "archive.renamed")
              (let ((r (cadr (assoc "group.rename" async-calls))))
                (should (= (plist-get r :group_id) 1))
                (should (equal (plist-get r :new_name)
                               "archive.renamed")))
              ;; `G DEL' with and without force prefix.
              (setq async-calls nil)
              (nnus-group-goto-gid 1)
              (nnus-group-delete-group nil)
              (should (eq (plist-get
                           (cadr (assoc "group.delete" async-calls))
                           :force)
                          :false))
              (setq async-calls nil)
              (nnus-group-delete-group '(4))
              (should (eq (plist-get
                           (cadr (assoc "group.delete" async-calls))
                           :force)
                          t))
              ;; `G x' async IMAP job + completion reload.
              (setq async-calls nil)
              (nnus-group-expunge-group)
              (let ((x (cadr (assoc "group.expunge" async-calls))))
                (should (= (plist-get x :group_id) 1))
                (should (eq (plist-get x :sync) :false)))
              (setq async-calls nil)
              (nnus-group--handle-event
               "job.state"
               '(:job 51 :kind "expunge" :state "done" :count 3))
              (accept-process-output nil 0.02)
              (should (assoc "group.list" async-calls)))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-modern-ui-header-line-and-hooks-p ()
  "Verify Group layouts, protocol badges, two-zone header, and hooks."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-ui-glyph-style 'ascii)
         (rows (list (vector 1 3 5 0 20 "comp.lang.lisp" "y" 0 nil 0 "Lisp")
                     (vector 2 3 2 1 10 "INBOX" nil 1 nil 1 "Mail")
                     (vector 3 3 1 0 3 "planet-emacs" nil 2 nil 2 "Feed")))
         (sync-events nil)
         (exit-count 0)
         (nnus-after-sync-functions
          (list (lambda (srv payload)
                  (push (cons srv payload) sync-events))))
         (nnus-before-exit-hook
          (list (lambda () (setq exit-count (1+ exit-count))))))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows))
              ((symbol-function 'nnus-agent-sync-state) #'ignore))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (should (consp header-line-format))
              (let ((hl (nnus-group--render-header-line)))
                (should (string-match-p "Groups:" hl))
                (should (string-match-p "8" hl)))
              (let ((txt (buffer-substring-no-properties
                          (point-min) (point-max))))
                (should (string-match-p "N +comp\\.lang\\.lisp" txt))
                (should (string-match-p "I +INBOX" txt))
                (should (string-match-p "F +planet-emacs" txt)))
              ;; Disabled header-line restores in-buffer classic title.
              (let ((nnus-ui-use-header-line nil))
                (textui-refresh buf)
                (should (null header-line-format))
                (should (string-match-p "Groups" (buffer-string))))
              ;; Sync completion fires `nnus-after-sync-functions'.
              (nnus-group--handle-event
               "job.state"
               '(:job 7 :kind "sync" :server "local" :state "done"))
              (should (= (length sync-events) 1))
              (should (equal (caar sync-events) "local"))
              ;; Exiting fires `nnus-before-exit-hook'.
              (nnus-group-exit)
              (should (= exit-count 1))))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-nerd-icons-preserves-font-family-p ()
  "Verify `*nnus-group*' keeps Nerd Font `:family' on glyph spans."
  (nnus-render-clear-caches)
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-ui-glyph-style 'nerd-icons)
         (rows (list (vector 1 3 5 2 20 "comp.lang.lisp" "y" 0
                             nil 0 "Lisp"))))
    (cl-letf (((symbol-function 'nnus-render-effective-glyph-style)
               (lambda (&optional _) 'nerd-icons))
              ((symbol-function 'require)
               (lambda (_feat &optional _file _noerror) t))
              ((symbol-function 'nerd-icons-mdicon)
               (lambda (name &rest _)
                 (propertize
                  (if (equal name "nf-md-star") "S" "N")
                  'face '(:family "Symbols Nerd Font Mono"))))
              ((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows))
              ((symbol-function 'nnus-agent-sync-state) #'ignore))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              (let ((case-fold-search nil))
                (goto-char (point-min))
                ;; Protocol badge preserves Nerd Font `:family'.
                (let ((p1 (search-forward "N" nil t)))
                  (should p1)
                  (should
                   (equal (get-text-property (1- p1) 'face)
                          '(nnus-group-protocol
                            (:family "Symbols Nerd Font Mono")))))
                ;; Right-side ticked star preserves Nerd Font `:family'.
                (let ((p2 (search-forward "S" nil t)))
                  (should p2)
                  (should
                   (equal (get-text-property (1- p2) 'face)
                          '(nnus-group-ticked
                            (:family "Symbols Nerd Font Mono"))))))))
        (nnus-render-clear-caches)
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-modern-layouts-sidebar-overlay-and-hotpath-p ()
  "Verify responsive tiers, sidebar `@server', overlay, bar, 0 px."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-ui-glyph-style 'ascii)
         (nnus-group-layout 'single-line)
         (rows (list
                (vector 1 1 12 3 80 "INBOX" nil 1 nil 0 "Work mail"
                        "fastmail" "imap" "opened")
                (vector 2 2 4 0 30 "INBOX" nil 1 nil 1 "Local mail"
                        "work-md" "maildir" "opened")
                (vector 3 3 9 0 50 "gmane.comp.emacs.devel.long.mirror"
                        "y" 0 nil 2 "Emacs dev list"
                        "local-inn" "nntp" "opened")))
         (px-calls 0)
         (async-calls nil))
    (cl-letf (((symbol-function 'string-pixel-width)
               (lambda (&rest _)
                 (setq px-calls (1+ px-calls))
                 0))
              ((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (nnus-group-test--fake-call rows))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (method params &rest _)
                 (push (cons method params) async-calls)
                 1))
              ((symbol-function 'nnus-agent-sync-state) #'ignore))
      (unwind-protect
          (let ((buf (nnus-group-open t)))
            (with-current-buffer buf
              ;; Focus overlay starts at bol+1 (excludes safe-gap).
              (let ((ov (car nnus-group--current-overlays)))
                (should (overlayp ov))
                (should (= (overlay-start ov)
                           (1+ (line-beginning-position)))))
              ;; Active Summary hook sets left safe-gap gutter bar.
              (run-hook-with-args
               'nnus-summary-active-group-functions 1)
              (textui-refresh buf)
              (nnus-group-goto-gid 1)
              (should (equal (char-after (line-beginning-position)) ?>))
              ;; Process mark `#` and ticked star `!` are orthogonal.
              (nnus-group-mark-group 1)
              (nnus-group-goto-gid 1)
              (let ((line (buffer-substring-no-properties
                           (line-beginning-position)
                           (line-end-position))))
                (should (string-match-p "#" line))
                (should (string-match-p "! 3" line)))
              ;; Narrow 26ch flat sidebar keeps `@server' disambig and
              ;; forces single-line even when `nnus-group-layout' is
              ;; `two-line'.
              (let* ((res-sb
                      (nnus-group-format-viewport
                       (list :rows rows
                             :entries
                             (nnus-group-format-flat-entries rows)
                             :width 26
                             :layout 'two-line
                             :sidebar-threshold 48
                             :show-desc t
                             :graphic-p nil
                             :gstyle 'ascii
                             :process-marks nil)))
                     (txt (plist-get res-sb :text)))
                (should (string-match-p "INBOX @fa" txt))
                (should (string-match-p "INBOX @wo" txt))
                (should-not (string-match-p "L1" txt)))
              ;; Wide two-line mode shows `L1' and toggles cleanly.
              (let* ((res-2l
                      (nnus-group-format-viewport
                       (list :rows rows
                             :entries
                             (nnus-group-format-flat-entries rows)
                             :width 100
                             :layout 'two-line
                             :sidebar-threshold 48
                             :show-desc t
                             :graphic-p t
                             :entry-padding 0.2
                             :gstyle 'unicode
                             :process-marks nil)))
                     (txt (plist-get res-2l :text))
                     (spans (plist-get res-2l :spans)))
                (should (string-match-p "L1" txt))
                (should (= (length (aref (car spans) 6)) 2))
                ;; GUI separator uses face `:height', never line-height.
                (let ((sep-pos (1- (aref (nth 1 spans) 3))))
                  (should (equal (aref txt sep-pos) ?\n))
                  (should (equal (get-text-property sep-pos 'face txt)
                                 '(:height 0.2)))
                  (should-not
                   (get-text-property sep-pos 'line-height txt))))
              ;; Offline banner soft-wraps cleanly via `nnus-wrap-text'.
              (let ((nnus-plugged nil))
                (textui-refresh buf)
                (should (string-match-p "Offline mode"
                                        (buffer-string))))
              ;; Interactive layout toggle switches cleanly.
              (let ((nnus-group-layout 'single-line))
                (nnus-group-toggle-layout)
                (should (eq nnus-group-layout 'two-line))
                (should (assoc "group.list" async-calls))
                (nnus-group-toggle-layout)
                (should (eq nnus-group-layout 'single-line))))
            (should (= px-calls 0))
            (nnus-window-quit t))
        (run-hook-with-args 'nnus-summary-active-group-functions nil)
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))))))

(ert-deftest nnus-group-live-daemon-14col-projections-and-two-line-p ()
  "Verify live `nnusd' 14-col `group.list', sparse projections, and reload."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-grp-proj-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (db (expand-file-name "meta.sqlite" dir))
           (md (expand-file-name "maildir" dir))
           (cfg (expand-file-name "config.toml" dir))
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (process-environment (nnus-test-sandbox-env dir))
           (daemon nil)
           (orig-alist display-buffer-alist)
           (nnus-window--saved-config nil)
           (nnus-ui-glyph-style 'ascii)
           (nnus-group-layout 'two-line))
      (make-directory (expand-file-name "INBOX/cur" md) t)
      (make-directory (expand-file-name "INBOX/new" md) t)
      (make-directory (expand-file-name "INBOX/tmp" md) t)
      (with-temp-file
          (expand-file-name "INBOX/cur/1700000001.P1Q1,U=1:2," md)
        (insert "From: Alice <a@ex.org>\r\n"
                "Subject: Live Maildir\r\n"
                "Date: Fri, 26 Dec 2026 10:00:00 +0000\r\n"
                "Message-ID: <el-md-1@ex.org>\r\n\r\n"
                "Body payload for live projection.\r\n"))
      (with-temp-file cfg
        (insert
         (format "[servers.work-md]\nkind = \"maildir\"\npath = %S\n" md)
         "[servers.news]\nkind = \"nntp\"\nhost = \"127.0.0.1\"\n"
         "body_storage = \"maildir\"\n"))
      (unwind-protect
          (progn
            (setq daemon
                  (nnus-test-start-daemon
                   "nnusd-grp-proj" nnusd sock db cfg))
            (nnus-ipc-ensure-connection)
            (nnus-ipc-call "server.browse"
                           '(:server "work-md" :refresh t))
            (nnus-ipc-call "group.subscribe"
                           '(:server "work-md" :names ["INBOX"]
                                     :level 2))
            (let ((sn (car (nnus-ipc-call "sync.now"
                                          '(:groups "all")))))
              (should (integerp (plist-get sn :job))))
            (let ((deadline (+ (float-time) 5.0)))
              (while (and (< (float-time) deadline)
                          (null
                           (let* ((r (car (nnus-ipc-call
                                           "group.list"
                                           '(:max_level 5
                                                        :with_detail t))))
                                  (dt (plist-get r :detail)))
                             (and (vectorp dt) (> (length dt) 0)
                                  (plist-get (aref dt 0)
                                             :maildir_bytes)))))
                (accept-process-output nil 0.03)))
            (let ((px-calls 0)
                  (buf nil))
              (cl-letf (((symbol-function 'string-pixel-width)
                         (lambda (&rest _)
                           (setq px-calls (1+ px-calls))
                           0)))
                (setq buf (nnus-group-open t))
                (with-current-buffer buf
                  (should (= (length (car nnus-group--rows)) 14))
                  (should (equal (aref (car nnus-group--rows) 11)
                                 "work-md"))
                  (should (equal (aref (car nnus-group--rows) 12)
                                 "maildir"))
                  (should (= (plist-get nnus-group--view-meta
                                        :config-warnings)
                             1))
                  (should (hash-table-p nnus-group--detail))
                  (let ((txt (buffer-string)))
                    (should (string-match-p "INBOX" txt))
                    (should (string-match-p "ext-maildir" txt))
                    (should (string-match-p "L2" txt)))
                  (nnus-group-exit)))
              (should (= px-calls 0))))
        (nnus-ipc-close-connection)
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-group-buffer-name)
          (kill-buffer nnus-group-buffer-name))
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(provide 'nnus-group-tests)
;;; nnus-group-tests.el ends here
