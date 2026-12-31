;;; nnus-summary-tests.el --- Summary view ERT suite -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-summary.el' and group/topic/browse entry hooks:
;; keymap audit across all 46 bindings, Gnus-aligned article count
;; selection prompts, anchored virtual scroll, 3-window cache hits,
;; `snap_expired' retry, `view.grew' non-jumping banner, seen-mark
;; exit branches, and live `nnusd' integration.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-group)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-test-helpers)
(require 'nnus-topic)

(ert-deftest nnus-summary-keymap-audit-p ()
  "Verify all 46 group/topic/browse/summary bindings and key rules."
  ;; Group entry bindings (7).
  (dolist (key '("RET" "=" "SPC" "M-SPC" "M-RET"
                 "C-M-<return>" "G M"))
    (should (commandp (keymap-lookup nnus-group-mode-map key))))
  ;; Topic entry bindings (3).
  (dolist (key '("RET" "=" "SPC"))
    (should (commandp (keymap-lookup nnus-topic-mode-map key))))
  ;; Browse entry bindings (3).
  (dolist (key '("RET" "=" "SPC"))
    (should (commandp (keymap-lookup nnus-browse-mode-map key))))
  ;; Summary bindings (115 total) plus virtual-scroll remaps.
  (should (eq (keymap-lookup nnus-summary-mode-map
                             "<remap> <self-insert-command>")
              #'undefined))
  (should (eq (keymap-lookup nnus-summary-mode-map "<follow-link>")
              'mouse-face))
  (dolist (key '("-" "0" "1" "2" "3" "4" "5" "6" "7" "8" "9"
                 "M-i" "C-c C-b" "C-c TAB" "C-c C-d"
                 "H i" "H h" "H d" "H v"
                 "C-l" "C-t" "="
                 "M-n" "G M-n" "M-p" "G M-p" "G g"
                 "Y g" "Y t" "Y d"
                 "C-x C-s" "Z R" "M-g" "Z G" "Z s"
                 "q" "Z Z" "Z Q" "Q" "Z E" "Z N" "Z P"
                 ;; Direct marking & clearing (21).
                 "d" "D" "!" "u" "U" "?" "E" "M-u" "M-U"
                 "C-w" "C-k" "M d" "M r" "M !" "M t" "M ?"
                 "M e" "M x" "M c" "M SPC" "M K"
                 ;; `M M <mark> <move>' precision matrix (25).
                 "M M d d" "M M d n" "M M d N" "M M d p" "M M d P"
                 "M M u u" "M M u n" "M M u N" "M M u p" "M M u P"
                 "M M ! !" "M M ! n" "M M ! N" "M M ! p" "M M ! P"
                 "M M ? ?" "M M ? n" "M M ? N" "M M ? p" "M M ? P"
                 "M M e e" "M M e n" "M M e N" "M M e p" "M M e P"
                 ;; Process/Prefix workset (25).
                 "#" "M-#" "M #" "M M-#"
                 "M P p" "M P u" "M P U" "M P i" "M P w" "M P y"
                 "M P k" "M P b" "M P a" "M P s" "M P S"
                 "M P t" "M P T" "M P r" "M P g" "M P R" "M P G"
                 "T #" "T M-#" "M-&" "&"
                 ;; Catch-up (9).
                 "M C" "M C-c" "M h" "M H"
                 "c" "Z c" "Z C" "Z n" "Z p"
                 ;; Summary limit stack (24).
                 "/ /" "/ s" "/ a" "/ A" "/ R" "/ x"
                 "/ u" "x" "/ m" "/ M" "/ t" "/ n"
                 "/ ." "/ r" "/ S" "/ d" "/ D" "/ c"
                 "/ T" "/ p" "/ C" "/ o" "/ N" "/ w"))
    (should (commandp (keymap-lookup nnus-summary-mode-map key))))
  ;; Forbidden `C-c C-g' and `C-c <letter>'.
  (should-not
   (commandp (keymap-lookup nnus-summary-mode-map "C-c C-g")))
  (dolist (ch (number-sequence ?a ?z))
    (should-not
     (commandp (keymap-lookup nnus-summary-mode-map
                              (format "C-c %c" ch))))
    (should-not
     (commandp (keymap-lookup nnus-summary-mode-map
                              (format "C-c %c" (upcase ch)))))))

(ert-deftest nnus-summary-resolve-selection-gnus-defaults-p ()
  "Verify Gnus-aligned prefix and large-group threshold prompting."
  ;; Default thresholds align with Gnus (200).
  (should (= nnus-summary-large-group-threshold 200))
  (should (= nnus-summary-large-ephemeral-threshold 200))
  ;; Normal unread group under threshold: unread-only, no prompt.
  (should (equal (nnus-summary-resolve-selection "comp.test" 50 2 500)
                 '(:all nil :last nil)))
  ;; Positive and negative numeric prefix: include read, no prompt.
  (should (equal (nnus-summary-resolve-selection
                  "comp.test" 50 0 500 40)
                 '(:all t :last 40)))
  (should (equal (nnus-summary-resolve-selection
                  "comp.test" 50 0 500 -25)
                 '(:all t :last -25)))
  (should-not (nnus-summary-resolve-selection "comp.test" 50 0 500 0))
  ;; Empty-unread group with total > 200 prompts with default 200.
  (let ((seen-prompt nil))
    (cl-letf (((symbol-function 'read-string)
               (lambda (prompt &optional _init _hist default _inh)
                 (setq seen-prompt prompt)
                 default)))
      (should (equal (nnus-summary-resolve-selection
                      "comp.read" 0 0 500)
                     '(:all t :last 200)))
      (should (string-match-p "available 500" seen-prompt))
      (should (string-match-p "default 200" seen-prompt))))
  ;; Large unread group prompts with default = unread count.
  (cl-letf (((symbol-function 'read-string)
             (lambda (_prompt &optional _init _hist default _inh)
               default)))
    (should (equal (nnus-summary-resolve-selection
                    "comp.big" 350 0 500)
                   '(:all nil :last nil))))
  ;; User typing smaller number at prompt narrows to that count.
  (cl-letf (((symbol-function 'read-string)
             (lambda (&rest _) "75")))
    (should (equal (nnus-summary-resolve-selection
                    "comp.big" 350 0 500)
                   '(:all nil :last 75))))
  ;; `C-g' during prompt returns nil cleanly.
  (cl-letf (((symbol-function 'read-string)
             (lambda (&rest _) (signal 'quit nil))))
    (should-not (nnus-summary-resolve-selection
                 "comp.big" 350 0 500))))

(defun nnus-summary-tests--make-rows (count)
  "Generate COUNT synthetic Summary positional rows for offline tests."
  (let ((v (make-vector count nil)))
    (dotimes (i count)
      (let* ((aid (+ 1001 i))
             (depth (if (= (mod i 4) 0) 0 1))
             (tflags (if (= (mod i 4) 0) (ash 1 9) (ash 1 8)))
             (mflags (if (= (mod i 2) 0)
                         (logior nnus-mflag-unread
                                 nnus-mflag-unseen)
                       nnus-mflag-unseen)))
        (aset v i (vector aid depth tflags mflags
                          (+ 1735000000 (* i 60))
                          (+ 10 i)
                          (format "Alice %d <a%d@example.org>" i i)
                          (format "Subject #%d" (1+ i))
                          0))))
    v))

(ert-deftest nnus-summary-virtual-scroll-grew-and-snap-expired-p ()
  "Verify cache hits, `view.grew' stability, `snap_expired', and exit."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (all-rows (nnus-summary-tests--make-rows 120))
         (cur-snap 1)
         (min-snap 1)
         (window-rpcs 0)
         (close-calls nil)
         (buf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("view.open"
                    (cons (list :view 42
                                :snap cur-snap
                                :group_id 7
                                :group "comp.virtual"
                                :server "local-nntp"
                                :total (length all-rows)
                                :unread 60
                                :unseen 120
                                :ephemeral (if (eq (plist-get params
                                                              :ephemeral)
                                                   t)
                                               t
                                             :false)
                                :cols ["aid" "depth" "tflags" "mflags"
                                       "date" "lines" "from" "subject"
                                       "score"])
                          ""))
                   ("view.window"
                    (setq window-rpcs (1+ window-rpcs))
                    (let ((req-snap (plist-get params :snap)))
                      (when (< req-snap min-snap)
                        (signal 'nnus-ipc-rpc-error
                                (list "snap_expired"
                                      "expired"
                                      (list :requested req-snap
                                            :current_snap cur-snap))))
                      (let* ((total (length all-rows))
                             (anc (plist-get params :anchor))
                             (at (plist-get params :at))
                             (bef (or (plist-get params :before) 10))
                             (aft (or (plist-get params :after) 40))
                             (idx
                              (cond
                               (anc
                                (or (cl-position
                                     anc all-rows
                                     :key #'nnus-summary-row-aid)
                                    0))
                               ((equal at "last") (1- total))
                               (t 0)))
                             (start (max 0 (- idx bef)))
                             (end (min total (+ idx 1 aft)))
                             (sub (cl-subseq all-rows start end))
                             (guides (make-vector (length sub) "")))
                        (cons (list :snap req-snap
                                    :anchor (nnus-summary-row-aid
                                             (aref all-rows idx))
                                    :index idx
                                    :start_index start
                                    :total total
                                    :fallback :false
                                    :rows sub
                                    :guides guides)
                              ""))))
                   ("view.next"
                    (let* ((from (plist-get params :from))
                           (dir (or (plist-get params :dir) 1))
                           (fidx (or (cl-position
                                      from all-rows
                                      :key #'nnus-summary-row-aid)
                                     0))
                           (nidx (max 0 (min (1- (length all-rows))
                                             (+ fidx (* 2 dir))))))
                      (cons (list :article_id (nnus-summary-row-aid
                                               (aref all-rows nidx))
                                  :index nidx
                                  :wrapped :false)
                            "")))
                   ("view.close"
                    (push params close-calls)
                    (cons (list :closed t :seen_merged 120) ""))
                   ("sync.now"
                    (cons (list :job 99) ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (progn
            (setq buf (nnus-summary-open :group 7 :all t :sync t))
            (with-current-buffer buf
              (should (= nnus-summary-total 120))
              (should (= nnus-summary-anchor-index 0))
              (should (= window-rpcs 1))
              ;; Scrolling within prefetched slice uses 0 extra RPCs.
              (nnus-summary-next-line 5)
              (should (= nnus-summary-anchor-index 5))
              (should (= window-rpcs 1))
              ;; Simulate `view.grew': viewport stays motionless,
              ;; header badge records `+3 new'.
              (let ((old-aid nnus-summary-anchor-aid)
                    (old-snap nnus-summary-snap))
                (setq cur-snap 2)
                (nnus-summary-handle-event
                 "view.grew"
                 (list :view 42 :snap_next 2 :pending 3))
                (should (= nnus-summary-snap old-snap))
                (should (= nnus-summary-snap-next 2))
                (should (= nnus-summary-pending-new 3))
                (should (= nnus-summary-anchor-aid old-aid)))
              ;; Expire snap 1 on daemon and jump to end -> auto-retries
              ;; with `current_snap = 3' without error!
              (setq cur-snap 3
                    min-snap 2)
              (nnus-summary-end-of-buffer)
              (should (= nnus-summary-snap 3))
              (should (= nnus-summary-anchor-index 119))
              ;; Verify rows remain rendered after in-place viewport
              ;; refreshes (adjacent `r-to'/`f-from' markers must not
              ;; collide and erase the rows region).
              (should (nnus-summary-refresh-viewport-in-place))
              (should (> (count-lines (point-min) (point-max)) 0))
              (should (= (length nnus-summary-rows)
                         (nnus-summary-visible-count)))
              (should (stringp (nnus-summary-render-header-line)))
              (should (nnus-summary-first-row-pos))
              (should (nnus-summary-goto-index 119))
              (should (= (nnus-summary-aid-at-point) 1120))
              (let ((txt (buffer-substring-no-properties
                          (point-min) (point-max))))
                (should (string-match-p "Subject #117" txt))
                (should (string-match-p "Alice 119" txt)))
              ;; Repeat in-place refresh a second time to verify stable
              ;; markers across consecutive fast-path scrolls.
              (let ((lc (count-lines (point-min) (point-max))))
                (should (nnus-summary-refresh-viewport-in-place))
                (should (= (count-lines (point-min) (point-max)) lc)))
              ;; `M-p' navigates unread backward.
              (nnus-summary-prev-unread-subject 1)
              (should (= nnus-summary-anchor-index 117))
              ;; `Q' exits with `merge_seen = :false'.
              (nnus-summary-exit-no-update))
            (should (eq (plist-get (car close-calls) :merge_seen)
                        :false))
            ;; Reopen and exit with `q' -> `merge_seen = t'.
            (setq buf (nnus-summary-open :group 7 :all t :sync t))
            (with-current-buffer buf
              (nnus-summary-exit))
            (should (eq (plist-get (car close-calls) :merge_seen) t)))
        (when (buffer-live-p buf)
          (kill-buffer buf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-summary-live-daemon-enter-scroll-and-seen-p ()
  "End-to-end Summary view test against a live `nnusd' daemon."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live Summary daemon test")
      (let* ((dir (make-temp-file "nnus-sum-live-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
             (daemon nil))
        (unwind-protect
            (progn
              (with-temp-file tsv
                (dotimes (i 40)
                  (let ((n (1+ i)))
                    (insert
                     (format
                      (concat
                       "comp.live\t%d\tSubject %d\t"
                       "Alice <a@ex.org>\t"
                       "Thu, 01 Jan 2026 00:%02d:00 +0000\t"
                       "<m%d@live.test>\t%s\t120\t12\t"
                       "Xref: local comp.live:%d\n")
                      n n (mod i 60) n
                      (if (> n 1) (format "<m%d@live.test>" (1- n)) "")
                      n)))))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "import-tsv" tsv
                                  "--server" "local-nntp"
                                  "--db" db)))
              (setq daemon
                    (nnus-test-start-daemon
                     "nnusd-sum" nnusd sock db))
              (let ((gbuf (nnus-group-open t)))
                (with-current-buffer gbuf
                  (should (nnus-group-select-group)))
                (let ((sbuf (get-buffer nnus-summary-buffer-name)))
                  (should (buffer-live-p sbuf))
                  (should (nnus-test-wait-summary-open sbuf))
                  (with-current-buffer sbuf
                    (should (= nnus-summary-total 40))
                    (should (= nnus-summary-unseen 40))
                    (nnus-summary-next-line 10)
                    (should (= nnus-summary-anchor-index 10))
                    (nnus-summary-goto-subject 35)
                    (should (= nnus-summary-anchor-index 34))
                    (nnus-summary-exit)))
                ;; Reopen: `mark[seen]' merged -> unseen == 0.
                (with-current-buffer gbuf
                  (should (nnus-group-select-group)))
                (let ((sbuf2 (get-buffer nnus-summary-buffer-name)))
                  (should (buffer-live-p sbuf2))
                  (should (nnus-test-wait-summary-open sbuf2))
                  (with-current-buffer sbuf2
                    (should (= nnus-summary-unseen 0))
                    (nnus-summary-exit-no-update)))
                (when (buffer-live-p gbuf)
                  (with-current-buffer gbuf
                    (nnus-group-exit)))))
          (nnus-ipc-close-connection)
          (setq display-buffer-alist orig-alist)
          (nnus-test-stop-daemon daemon)
          (ignore-errors (delete-directory dir t)))))))

(ert-deftest nnus-summary-marks-process-and-catchup-offline-p ()
  "Verify optimistic single-row repaint, `M M', `#', `M-&', and `c'."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-summary-confirm-catchup t)
         (nnus-ipc-remote-wait-policy 'wait-explicit)
         (all-rows (nnus-summary-tests--make-rows 10))
         (mark-rpcs nil)
         (proc-rpcs nil)
         (open-rpcs nil)
         (proc-set nil)
         (buf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("view.open"
                    (push params open-rpcs)
                    (cons (list :view 77 :snap 1 :group_id 9
                                :group "comp.mark"
                                :server "local-nntp"
                                :total (length all-rows)
                                :unread 5 :unseen 10
                                :ephemeral :false
                                :cols ["aid" "depth" "tflags" "mflags"
                                       "date" "lines" "from" "subject"
                                       "score"])
                          ""))
                   ("view.window"
                    (let ((guides (make-vector (length all-rows) "")))
                      (cons (list :snap 1 :anchor 1001 :index 0
                                  :start_index 0
                                  :total (length all-rows)
                                  :fallback :false
                                  :rows (cl-map 'vector #'copy-sequence
                                                all-rows)
                                  :guides guides)
                            "")))
                   ("view.process"
                    (push params proc-rpcs)
                    (let ((op (plist-get params :op))
                          (cur (plist-get (plist-get params :targets)
                                          :current)))
                      (pcase op
                        ("set"
                         (push cur proc-set)
                         (cons (list :count (length proc-set)
                                     :resolved (vector cur)
                                     :stack_depth 0)
                               ""))
                        ("clear"
                         (setq proc-set (delq cur proc-set))
                         (cons (list :count (length proc-set)
                                     :resolved (vector cur)
                                     :stack_depth 0)
                               ""))
                        ("push"
                         (cons (list :count (length proc-set)
                                     :resolved (vconcat proc-set)
                                     :stack_depth 1)
                               ""))
                        ("pop"
                         (cons (list :count (length proc-set)
                                     :resolved (vconcat proc-set)
                                     :stack_depth 0)
                               ""))
                        ("none"
                         (let ((prev (vconcat proc-set)))
                           (setq proc-set nil)
                           (cons (list :count 0 :resolved prev
                                       :stack_depth 0)
                                 "")))
                        ("match"
                         (cons (list :count (length proc-set)
                                     :resolved [1001 1002]
                                     :stack_depth 0)
                               ""))
                        (_
                         (cons (list :count (length proc-set)
                                     :resolved (vconcat proc-set)
                                     :stack_depth 0)
                               "")))))
                   ("marks.apply"
                    (push params mark-rpcs)
                    (let* ((tg (plist-get params :targets))
                           (cur (plist-get tg :current))
                           (aids (or (plist-get tg :article_ids)
                                     (and (plist-get tg :process)
                                          proc-set
                                          (prog1 (vconcat proc-set)
                                            (setq proc-set nil)))
                                     (and cur (vector cur))
                                     [1001 1003 1005])))
                      (cons (list :unread 3
                                  :resolved aids
                                  :xref []
                                  :process_count (length proc-set))
                            "")))
                   ("view.close"
                    (cons (list :closed t :seen_merged 0) ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (progn
            (setq buf (nnus-summary-open :group 9 :all t :sync t))
            (with-current-buffer buf
              ;; Single-row `M M ! !' repaints ticked slot in place
              ;; without disturbing buffer line count.
              (let ((lc (count-lines (point-min) (point-max))))
                (nnus-summary-put-mark-as-ticked)
                (should (= (count-lines (point-min) (point-max)) lc))
                (should (string-match-p
                         "[!★]"
                         (buffer-substring-no-properties
                          (line-beginning-position)
                          (line-end-position))))
                (should (= nnus-summary-anchor-index 0)))
              ;; `#` adds process mark in col 2 and advances point.
              (nnus-summary-mark-as-processable nil)
              (should (= nnus-summary-process-count 1))
              (should (= nnus-summary-anchor-index 1))
              ;; `M-& d' sends single batched `marks.apply' with
              ;; `:process t' and consumes process marks.
              (cl-letf (((symbol-function 'read-key-sequence-vector)
                         (lambda (&rest _) [?d])))
                (nnus-summary-universal-argument nil))
              (should (equal (plist-get (car mark-rpcs) :op) "read"))
              (should (eq (plist-get (plist-get (car mark-rpcs)
                                                :targets)
                                     :process)
                          t))
              (should (= nnus-summary-process-count 0))
              ;; `&` matches via `view.process' `match' and batches
              ;; `marks.apply' with `:article_ids [1001 1002]'.
              (nnus-summary-execute-command "Subject" "Subject" [?!])
              (should (equal (plist-get (car proc-rpcs) :op) "match"))
              (should (equal (plist-get (car mark-rpcs) :op) "tick"))
              (should (equal (plist-get (plist-get (car mark-rpcs)
                                                   :targets)
                                        :article_ids)
                             [1001 1002]))
              ;; `c' respects `nnus-summary-confirm-catchup' decline.
              (cl-letf (((symbol-function 'y-or-n-p)
                         (lambda (&rest _) nil)))
                (should-not (nnus-summary-catchup)))
              ;; `Y d' reopens with `:include_dormant t'.
              (nnus-summary-insert-dormant-articles)
              (should (eq (plist-get (car open-rpcs) :include_dormant)
                          t))
              ;; `c' followed immediately by `q' defers `view.close'
              ;; until the async `marks.apply' callback runs.
              (let ((async-cbs nil)
                    (closed-views nil))
                (cl-letf (((symbol-function 'nnus-ipc-call-async)
                           (lambda (method params cb &optional _ecb _b)
                             (if (equal method "view.close")
                                 (push params closed-views)
                               (push (cons method cb) async-cbs))))
                          ((symbol-function 'nnus-ipc-connected-p)
                           (lambda () t)))
                  (should (nnus-summary-catchup nil t))
                  (nnus-summary-exit-no-update)
                  (should (null closed-views))
                  (should (= (length async-cbs) 1))
                  (funcall (cdar async-cbs)
                           '(:unread 0 :applied 2 :resolved []) nil)
                  (should (= (length closed-views) 1))
                  (should (eql (plist-get (car closed-views) :view)
                               77))))))
        (when (buffer-live-p buf)
          (kill-buffer buf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-summary-live-daemon-marks-xref-and-process-p ()
  "End-to-end marks, `#` stack, `Y d`, and NNTP Xref against `nnusd'."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live Summary marks test")
      (let* ((dir (make-temp-file "nnus-sum-marks-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (nnus-summary-confirm-catchup nil)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
             (daemon nil))
        (unwind-protect
            (progn
              (with-temp-file tsv
                (insert
                 (concat
                  "comp.x1\t1\tRoot thread\tAlice <a@ex>\t"
                  "Thu, 01 Jan 2026 00:00:00 +0000\t<x1@ex>\t\t"
                  "120\t10\tXref: local comp.x1:1 comp.x2:10\n"
                  "comp.x2\t10\tRoot thread\tAlice <a@ex>\t"
                  "Thu, 01 Jan 2026 00:00:00 +0000\t<x1@ex>\t\t"
                  "120\t10\tXref: local comp.x1:1 comp.x2:10\n"
                  "comp.x1\t2\tRe: Root thread\tBob <b@ex>\t"
                  "Thu, 01 Jan 2026 00:01:00 +0000\t<x2@ex>\t<x1@ex>\t"
                  "120\t12\tXref: local comp.x1:2\n"
                  "comp.x1\t3\tStandalone dormant\tCarol <c@ex>\t"
                  "Thu, 01 Jan 2026 00:02:00 +0000\t<x3@ex>\t\t"
                  "120\t8\tXref: local comp.x1:3\n")))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "import-tsv" tsv
                                  "--server" "local-nntp"
                                  "--db" db)))
              ;; Mark #3 dormant via CLI before launching daemon.
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "mark" "--group" "1"
                                  "--nums" "3" "--op" "dormant"
                                  "--db" db)))
              (setq daemon
                    (nnus-test-start-daemon
                     "nnusd-marks" nnusd sock db))
              ;; Open `comp.x1' unread-only: dormant #3 is hidden per
              ;; strict Gnus defaults (`total == 2').
              (let ((sbuf (nnus-summary-open :group 1 :all nil)))
                (should (nnus-test-wait-summary-open sbuf))
                (with-current-buffer sbuf
                  (should (= nnus-summary-total 2))
                  ;; `Y d' pulls standalone dormant #3 into view.
                  (nnus-summary-insert-dormant-articles)
                  (let ((deadline (+ (float-time) 2.0)))
                    (while (and (< nnus-summary-total 3)
                                (< (float-time) deadline))
                      (accept-process-output nil 0.02)))
                  (should (= nnus-summary-total 3))
                  ;; `T #' marks subthread (#1 + #2), `M-& d' marks
                  ;; both read and propagates Xref to `comp.x2'.
                  (nnus-summary-beginning-of-buffer)
                  (nnus-summary-mark-thread)
                  (should (= nnus-summary-process-count 2))
                  (cl-letf (((symbol-function 'read-key-sequence-vector)
                             (lambda (&rest _) [?d])))
                    (nnus-summary-universal-argument nil))
                  (should (= nnus-summary-process-count 0))
                  (should (= nnus-summary-unread 1))
                  ;; `M P y' pops the consumed process set back.
                  (nnus-summary-yank-process-mark)
                  (should (= nnus-summary-process-count 2))
                  ;; Verify `comp.x2' unread dropped to 0 via Xref.
                  (let* ((gl (car (nnus-ipc-call "group.list"
                                                 '(:max_level 5))))
                         (g2 (seq-find (lambda (r)
                                         (equal (aref r 5) "comp.x2"))
                                       (plist-get gl :rows))))
                    (should g2)
                    (should (= (aref g2 2) 0)))
                  ;; Clear process marks, re-mark #1 unread, tick #2,
                  ;; then verify `c' keeps ticked #2 + dormant #3
                  ;; (`unread == 2') while `C' clears them all (`0').
                  (nnus-summary-unmark-all-processable)
                  (nnus-summary-beginning-of-buffer)
                  (nnus-summary-clear-mark-forward 1)
                  (nnus-summary-tick-article-forward 1)
                  ;; Verify `:omit_resolved t' returns scalar `:applied'
                  ;; with empty `:resolved' vector.
                  (let ((om (car (nnus-ipc-call
                                  "marks.apply"
                                  (list :view nnus-summary-view
                                        :op "seen"
                                        :scope "all"
                                        :omit_resolved t)))))
                    (should (= (plist-get om :applied) 3))
                    (should (= (length (plist-get om :resolved)) 0)))
                  (should (nnus-summary-catchup nil t))
                  (let ((deadline (+ (float-time) 2.0)))
                    (while (and (or (/= nnus-summary-unread 2)
                                    (/= 0 (logand
                                           (nnus-summary-row-mflags
                                            (aref nnus-summary-rows 0))
                                           nnus-mflag-unread)))
                                (< (float-time) deadline))
                      (accept-process-output nil 0.02)))
                  (should (= nnus-summary-unread 2))
                  (should (zerop (logand (nnus-summary-row-mflags
                                          (aref nnus-summary-rows 0))
                                         nnus-mflag-unread)))
                  (should (/= 0 (logand (nnus-summary-row-mflags
                                         (aref nnus-summary-rows 1))
                                        nnus-mflag-ticked)))
                  (should (nnus-summary-catchup-all t))
                  (let ((deadline (+ (float-time) 2.0)))
                    (while (and (or (/= nnus-summary-unread 0)
                                    (/= 0 (logand
                                           (nnus-summary-row-mflags
                                            (aref nnus-summary-rows 1))
                                           nnus-mflag-ticked)))
                                (< (float-time) deadline))
                      (accept-process-output nil 0.02)))
                  (should (= nnus-summary-unread 0))
                  (should (zerop (logand (nnus-summary-row-mflags
                                          (aref nnus-summary-rows 1))
                                         nnus-mflag-ticked)))
                  (nnus-summary-exit-no-update)))
              ;; Verify SQLite store invariants via `nnusctl db verify'.
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "verify" "--db" db))))
          (nnus-ipc-close-connection)
          (setq display-buffer-alist orig-alist)
          (nnus-test-stop-daemon daemon)
          (ignore-errors (delete-directory dir t)))))))

(ert-deftest nnus-summary-view-grew-defers-adopt-off-filter-p ()
  "Verify empty Summary `view.grew' defers `adopt-snap' off filter."
  (let ((adopted nil)
        (in-filter-when-adopted 'unset)
        (fake-in-filter t))
    (let ((buf (get-buffer-create nnus-summary-buffer-name)))
      (unwind-protect
          (progn
            (with-current-buffer buf
              (setq nnus-summary-view 42
                    nnus-summary-total 0
                    nnus-summary-snap-next nil
                    nnus-summary-pending-new 0))
            (cl-letf (((symbol-function 'nnus-summary-adopt-snap)
                       (lambda (snap _keep)
                         (setq adopted snap
                               in-filter-when-adopted
                               fake-in-filter))))
              ;; Fire event synchronously as if inside IPC filter.
              (nnus-summary-handle-event
               "view.grew" '(:view 42 :snap_next 2 :pending 5))
              ;; Must NOT have run synchronously on the filter stack.
              (should-not adopted)
              (setq fake-in-filter nil)
              ;; Drain zero-delay timer off-filter.
              (accept-process-output nil 0.05)
              (should (eql adopted 2))
              (should-not in-filter-when-adopted)))
        (when (buffer-live-p buf)
          (kill-buffer buf))))))

(ert-deftest nnus-summary-async-open-stale-search-and-url-p ()
  "Verify default non-blocking open, stale close, search, and `w'."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-ipc-remote-wait-policy 'non-blocking)
         (all-rows (nnus-summary-tests--make-rows 3))
         (async-reqs nil)
         (closed-views nil)
         (opened-url nil)
         (buf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection) #'ignore)
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'browse-url)
               (lambda (u &rest _) (setq opened-url u)))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method params)
                 (pcase method
                   ("view.window"
                    (let* ((idx (or (plist-get params :prev_index) 0)))
                      (cons (list :snap 1 :anchor (+ 1001 idx)
                                  :index idx :start_index 0 :total 3
                                  :fallback :false :rows all-rows
                                  :guides ["" "" ""])
                            "")))
                   ("article.get"
                    (let* ((aid (plist-get params :article_id))
                           (txt "Matched body\n")
                           (b (encode-coding-string txt 'utf-8-unix)))
                      (cons
                       (list :article_id aid :state 2 :mime_class 0
                             :headers [["From" "Bob"]]
                             :parts (vector
                                     (list :id 1 :kind "text"
                                           :mime "text/plain"
                                           :fold :false
                                           :bytes (string-bytes b)
                                           :lines 1
                                           :blob (vector
                                                  0 (string-bytes b))))
                             :unread 2
                             :mflags nnus-mflag-fetched
                             :thread '(:parent nil :root 1001 :depth 0))
                       b)))
                   ("view.close"
                    (push (plist-get params :view) closed-views)
                    (cons (list :closed t :seen_merged 0) ""))
                   (_ (cons nil "")))))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (method params ok &optional _err)
                 (if (equal method "view.close")
                     (push (plist-get params :view) closed-views)
                   (push (list method params ok) async-reqs))
                 1)))
      (unwind-protect
          (progn
            ;; Two back-to-back async opens: first reply becomes stale
            ;; and must trigger orphan `view.close' without overwriting.
            (setq buf (nnus-summary-open :group 1 :all t))
            (should (null (buffer-local-value 'nnus-summary-view buf)))
            (setq buf (nnus-summary-open :group 2 :all t))
            (should (= (length async-reqs) 2))
            (let ((second (car async-reqs))
                  (first (cadr async-reqs)))
              (setq async-reqs nil)
              ;; Deliver stale first open reply -> orphan close(11).
              (funcall (nth 2 first)
                       (list :view 11 :snap 1 :group_id 1 :group "g.old"
                             :server "s" :total 3 :unread 3 :unseen 3
                             :ephemeral :false)
                       "")
              (should (member 11 closed-views))
              (should (null (buffer-local-value
                             'nnus-summary-view buf)))
              ;; Deliver current second open reply -> adopts view 22.
              (funcall (nth 2 second)
                       (list :view 22 :snap 1 :group_id 2 :group "g.new"
                             :server "s" :total 3 :unread 3 :unseen 3
                             :ephemeral :false)
                       "")
              (with-current-buffer buf
                (should (= nnus-summary-view 22))
                (should (= nnus-summary-total 3))
                ;; Async `M-s M-s' returns immediately and chains.
                (nnus-summary-search-article-forward "NEEDLE")
                (should (= (length async-reqs) 1))
                (should (equal (car (car async-reqs)) "article.get"))
                (let ((cb1 (nth 2 (pop async-reqs)))
                      (b1 (encode-coding-string "No hit\n" 'utf-8-unix)))
                  (funcall cb1
                           (list :article_id 1002 :state 2 :mime_class 0
                                 :headers [["From" "A"]]
                                 :parts (vector
                                         (list :id 1 :kind "text"
                                               :mime "text/plain"
                                               :bytes (string-bytes b1)
                                               :blob
                                               (vector
                                                0 (string-bytes b1)))))
                           b1))
                ;; Chained to row 2 (aid 1003).
                (should (= (length async-reqs) 1))
                (let ((cb2 (nth 2 (pop async-reqs)))
                      (b2 (encode-coding-string
                           "Found NEEDLE here\n" 'utf-8-unix)))
                  (funcall cb2
                           (list :article_id 1003 :state 2 :mime_class 0
                                 :headers [["From" "B"]]
                                 :parts (vector
                                         (list :id 1 :kind "text"
                                               :mime "text/plain"
                                               :bytes (string-bytes b2)
                                               :blob
                                               (vector
                                                0 (string-bytes b2)))))
                           b2))
                (should (= nnus-summary-anchor-index 2))
                ;; Non-blocking `w' on uncached row 0 queues async
                ;; `article.get' and opens URL in `:on-ready'.
                (nnus-summary-beginning-of-buffer)
                (setq async-reqs nil)
                (nnus-summary-browse-url)
                (should (= (length async-reqs) 1))
                (should-not opened-url)
                (let ((wcb (nth 2 (pop async-reqs)))
                      (wb (encode-coding-string
                           "Visit https://example.org/async now\n"
                           'utf-8-unix)))
                  (funcall wcb
                           (list :article_id 1001 :state 2 :mime_class 0
                                 :headers [["From" "A"]]
                                 :parts (vector
                                         (list :id 1 :kind "text"
                                               :mime "text/plain"
                                               :fold :false
                                               :bytes (string-bytes wb)
                                               :lines 1
                                               :blob
                                               (vector
                                                0 (string-bytes wb))))
                                 :fetched_remote t)
                           wb))
                (should (equal opened-url
                               "https://example.org/async"))
                ;; Placeholder/error status on an uncached article must
                ;; not count as loaded; pressing `w' retries cleanly.
                (setq opened-url nil
                      async-reqs nil)
                (aset (aref nnus-summary-rows 0) 3 1)
                (with-current-buffer
                    (get-buffer nnus-article-buffer-name)
                  (setq nnus-article--status
                        "[Fetching article 1001...]"))
                (should-not (nnus-summary--article-showing-current-p))
                (nnus-summary-browse-url)
                (should (= (length async-reqs) 1)))))
        (nnus-article-close)
        (when (buffer-live-p buf)
          (kill-buffer buf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-summary-describe-group-jobs-and-cold-auth-p ()
  "Verify `nnus-summary-describe-group' jobs, cold auth, and refresh."
  (let ((msgs nil)
        (seen-refresh nil)
        (mode 'job))
    (cl-letf (((symbol-function 'nnus-ipc-call)
               (lambda (method params)
                 (should (equal method "group.describe"))
                 (push (plist-get params :refresh) seen-refresh)
                 (pcase mode
                   ('job
                    (cons (list :rows [[7 nil]] :jobs [11]) ""))
                   ('cold
                    (cons (list :rows [[7 nil]]
                                :jobs []
                                :refresh_skipped "cold_auth")
                          ""))
                   ('cached
                    (cons (list :rows [[7 "Emacs development"]]
                                :jobs [])
                          "")))))
              ((symbol-function 'message)
               (lambda (fmt &rest args)
                 (push (apply #'format fmt args) msgs))))
      (with-temp-buffer
        (setq-local nnus-summary-gid 7)
        (setq-local nnus-summary-group-name "gmane.emacs.devel")
        (let ((nnus-ipc-remote-wait-policy 'non-blocking))
          (nnus-summary-describe-group)
          (should (string-match-p "refreshing in background" (car msgs)))
          (setq mode 'cold)
          (nnus-summary-describe-group)
          (should (string-match-p "C-u to refresh" (car msgs)))
          (setq mode 'cached)
          (nnus-summary-describe-group '(4))
          (should (equal (car msgs)
                         "gmane.emacs.devel: Emacs development"))
          (should (equal (car seen-refresh) t)))))))

(ert-deftest nnus-summary-limit-commands-and-delegation-p ()
  "Verify all 24 Summary limit commands, Article delegation, and UI."
  (require 'nnus-article)
  ;; All 24 limit keys exist in Summary, and `/' + `x' delegate cleanly
  ;; from `*nnus-article*' via `nnus-article-read-summary-keys'.
  (dolist (key '("/ /" "/ s" "/ a" "/ A" "/ R" "/ x"
                 "/ u" "x" "/ m" "/ M" "/ t" "/ n"
                 "/ ." "/ r" "/ S" "/ d" "/ D" "/ c"
                 "/ T" "/ p" "/ C" "/ o" "/ N" "/ w"))
    (should (commandp (keymap-lookup nnus-summary-mode-map key))))
  (should (eq (keymap-lookup nnus-article-mode-map "/")
              #'nnus-article-read-summary-keys))
  (should (eq (keymap-lookup nnus-article-mode-map "x")
              #'nnus-article-read-summary-keys))
  ;; Exercise offline RPC wiring for push/pop, `/ t' polarity, `/ C',
  ;; `/ o' prompting, `/ N' non-blocking job, and header/footer badges.
  (let ((calls nil)
        (msgs nil)
        (cur-snap 1)
        (orig-alist display-buffer-alist)
        (nnus-window--saved-config nil)
        (rows (nnus-summary-tests--make-rows 6))
        (buf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'message)
               (lambda (fmt &rest args)
                 (push (apply #'format fmt args) msgs)))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (push (cons method params) calls)
                 (pcase method
                   ("view.open"
                    (cons (list :view 77 :snap 1 :group_id 9
                                :group "comp.lim" :server "local"
                                :total 6 :unread 3 :unseen 6
                                :ephemeral :false
                                :cols ["aid" "depth" "tflags" "mflags"
                                       "date" "lines" "from" "subject"
                                       "score"])
                          ""))
                   ("view.window"
                    (let* ((sub (cl-subseq rows 0 (min 6 (length rows))))
                           (g (make-vector (length sub) "")))
                      (cons (list :snap (plist-get params :snap)
                                  :anchor (if (> (length sub) 0)
                                              (aref (aref sub 0) 0)
                                            0)
                                  :index 0 :start_index 0
                                  :total (length sub)
                                  :fallback :false
                                  :rows sub :guides g)
                            "")))
                   ("view.limit.push"
                    (let ((op (plist-get params :op)))
                      (pcase op
                        ("insert-old"
                         (if (and (null (plist-get params :count))
                                  (not (eq (plist-get params :all) t)))
                             (cons (list :snap cur-snap :total 6
                                         :unread 3 :unseen 6
                                         :removed 0 :depth 0
                                         :label "" :unknown 0
                                         :process_count 0
                                         :prompt_needed t
                                         :available 250
                                         :changed :false)
                                   "")
                           (setq cur-snap (1+ cur-snap))
                           (cons (list :snap cur-snap :total 6
                                       :unread 3 :unseen 6
                                       :removed -10 :depth 1
                                       :label "/o +10" :unknown 0
                                       :process_count 0
                                       :prompt_needed :false
                                       :available 10
                                       :changed t)
                                 "")))
                        ("insert-new"
                         (cons (list :snap cur-snap :total 6
                                     :unread 3 :unseen 6
                                     :removed 0 :depth 0
                                     :label "" :unknown 0
                                     :process_count 0
                                     :prompt_needed :false
                                     :available 0
                                     :changed :false
                                     :job 55)
                               ""))
                        (_
                         (setq cur-snap (1+ cur-snap))
                         (cons (list :snap cur-snap :total 2
                                     :unread 1 :unseen 2
                                     :removed 4 :depth 1
                                     :label (format "/%s" op)
                                     :unknown (if (equal op "recipient")
                                                  5
                                                0)
                                     :process_count 0
                                     :prompt_needed :false
                                     :available 0
                                     :changed t)
                               "")))))
                   ("view.limit.pop"
                    (setq cur-snap (1+ cur-snap))
                    (cons (list :snap cur-snap :total 6
                                :unread 3 :unseen 6
                                :removed -4 :depth 0
                                :label "" :unknown 0
                                :process_count 0
                                :prompt_needed :false
                                :available 0
                                :changed t)
                          ""))
                   ("marks.apply"
                    (cons (list :unread 1 :resolved [1002 1004]
                                :xref [] :process_count 0)
                          ""))
                   ("view.close"
                    (cons (list :closed t :seen_merged 6) ""))))))
      (unwind-protect
          (progn
            (setq buf (nnus-summary-open :group 9 :all t :sync t))
            (with-current-buffer buf
              ;; `/ a' pushes limit & updates header/footer badges.
              (nnus-summary-limit-to-author "alice")
              (should (= nnus-summary-limit-depth 1))
              (should (string-match-p "limit 1"
                                      (nnus-summary-header-limit-badge)))
              (should (string-match-p "lim:1"
                                      (nnus-summary-footer-string)))
              ;; `/ t' default sets younger=:false; prefix sets t.
              (nnus-summary-limit-to-age 7 nil)
              (let ((last-push (assoc "view.limit.push" calls)))
                (should (equal (plist-get (cdr last-push) :op) "age"))
                (should (eq (plist-get (cdr last-push) :younger) :false)))
              (nnus-summary-limit-to-age 7 '(4))
              (let ((last-push (assoc "view.limit.push" calls)))
                (should (eq (plist-get (cdr last-push) :younger) t)))
              ;; `/ R' reports unknown count in echo area.
              (nnus-summary-limit-to-recipient "maintainers")
              (should (string-match-p "5 unknown" (car msgs)))
              ;; `/ C' calls `marks.apply' with scope `"excluded"'.
              (nnus-summary-limit-mark-excluded-as-read nil)
              (let ((mcall (assoc "marks.apply" calls)))
                (should (equal (plist-get (cdr mcall) :scope)
                               "excluded"))
                (should-not (plist-get (cdr mcall) :include_protected)))
              ;; `/ w' pops limit back to depth 0.
              (nnus-summary-pop-limit)
              (should (= nnus-summary-limit-depth 0))
              ;; `/ o' prompts when `prompt_needed' is returned.
              (cl-letf (((symbol-function 'read-string)
                         (lambda (&rest _) "10")))
                (nnus-summary-insert-old-articles nil))
              (let ((last-push (assoc "view.limit.push" calls)))
                (should (equal (plist-get (cdr last-push) :op)
                               "insert-old"))
                (should (= (plist-get (cdr last-push) :count) 10)))
              ;; `/ N' sets non-blocking sync job cleanly.
              (nnus-summary-insert-new-articles)
              (should (= nnus-summary-sync-job 55))))
        (when (buffer-live-p buf)
          (kill-buffer buf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-summary-live-daemon-limit-stack-p ()
  "End-to-end Summary limit stack against live `nnusd'."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live Summary limit test")
      (let* ((dir (make-temp-file "nnus-sum-lim-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
             (daemon nil)
             (buf nil))
        (unwind-protect
            (progn
              (with-temp-file tsv
                (insert
                 (concat
                  "comp.lim\t1\tAlpha root\tAlice <alice@ex>\t"
                  "Thu, 01 Jan 2026 00:00:00 +0000\t<l1@ex>\t\t"
                  "120\t10\tXref: local comp.lim:1\n"
                  "comp.lim\t2\tRe: Alpha root\tBob <bob@ex>\t"
                  "Fri, 02 Jan 2026 00:00:00 +0000\t<l2@ex>\t<l1@ex>\t"
                  "120\t12\tXref: local comp.lim:2\n"
                  "comp.lim\t3\tSolo topic\tAlice <alice@ex>\t"
                  "Sat, 03 Jan 2026 00:00:00 +0000\t<l3@ex>\t\t"
                  "120\t8\tXref: local comp.lim:3\n")))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "import-tsv" tsv
                                  "--server" "local-nntp"
                                  "--db" db)))
              (setq daemon
                    (nnus-test-start-daemon
                     "nnusd-lim" nnusd sock db))
              (let* ((glist (car (nnus-ipc-call "group.list"
                                                '(:max_level 9))))
                     (gid (aref (aref (plist-get glist :rows) 0) 0)))
                (setq buf (nnus-summary-open :group gid :all t
                                             :sync t))
                (with-current-buffer buf
                  (should (= nnus-summary-total 3))
                  ;; Push author limit -> 2 rows; mark 1 read; pop ->
                  ;; 3 rows with live read mark preserved!
                  (nnus-summary-limit-to-author "alice")
                  (should (= nnus-summary-total 2))
                  (should (= nnus-summary-limit-depth 1))
                  (nnus-summary-mark-as-read-forward 1)
                  ;; `/ u' narrows to remaining 1 unread Alice row.
                  (nnus-summary-limit-to-unread nil)
                  (should (= nnus-summary-total 1))
                  (should (= nnus-summary-limit-depth 2))
                  ;; `/ C' marks excluded unread (#2 Bob) read.
                  (should (= (nnus-summary-limit-mark-excluded-as-read)
                             1))
                  ;; `/ w' pops 1 level back to 2 Alice rows.
                  (nnus-summary-pop-limit)
                  (should (= nnus-summary-total 2))
                  (should (= nnus-summary-limit-depth 1))
                  ;; `C-u / w' restores all 3 rows, unread count == 1.
                  (nnus-summary-pop-limit '(4))
                  (should (= nnus-summary-total 3))
                  (should (= nnus-summary-limit-depth 0))
                  (should (= nnus-summary-unread 1))
                  ;; Empty stack `/ w' signals user-error.
                  (should-error (nnus-summary-pop-limit)
                                :type 'user-error))))
          (when (buffer-live-p buf)
            (kill-buffer buf))
          (nnus-ipc-disconnect nil)
          (when (process-live-p daemon)
            (delete-process daemon))
          (ignore-errors (delete-directory dir t))
          (setq display-buffer-alist orig-alist))))))

(ert-deftest nnus-summary-thread-sort-keymaps-and-delegation-p ()
  "Verify all 34 threading/sorting bindings and Article delegation."
  (require 'nnus-article)
  (dolist (key '("T h" "C-M-h" "T s" "C-M-s" "T H" "T S"
                 "T T" "C-M-t" "T k" "C-M-k" "T t"
                 "T n" "C-M-f" "M-<down>" "T p" "C-M-b" "M-<up>"
                 "T u" "T d" "T o" "T #" "T M-#"
                 "C-c C-s C-n" "C-c C-s RET C-n"
                 "C-c C-s C-d" "C-c C-s RET C-d"
                 "C-c C-s C-a" "C-c C-s C-t" "C-c C-s C-s"
                 "C-c C-s C-l" "C-c C-s C-c" "C-c C-s C-u"
                 "C-c C-s C-x" "C-c C-s RET RET"
                 "C-c C-s C-r" "C-c C-s C-o"))
    (should (commandp (keymap-lookup nnus-summary-mode-map key))))
  ;; Thread keys delegate from `*nnus-article*' cleanly.
  (dolist (key '("T" "C-M-h" "C-M-s" "C-M-t" "C-M-k"
                 "C-M-f" "C-M-b" "M-<up>" "M-<down>"))
    (should (eq (keymap-lookup nnus-article-mode-map key)
                #'nnus-article-read-summary-keys))))

(ert-deftest nnus-summary-live-daemon-thread-and-sort-p ()
  "End-to-end Summary thread fold/nav/kill/toggle and sorting tests."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live thread/sort test")
      (let* ((dir (make-temp-file "nnus-sum-ts-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (nnus-summary-hide-killed-threads t)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
             (daemon nil)
             (buf nil))
        (unwind-protect
            (progn
              (with-temp-file tsv
                (insert
                 (concat
                  "comp.ts\t1\tZebra root\tCharlie <c@ex>\t"
                  "Thu, 01 Jan 2026 00:01:00 +0000\t<s1@ex>\t\t"
                  "500\t100\tXref: local comp.ts:1\n"
                  "comp.ts\t2\tRe: Zebra root\tEve <e@ex>\t"
                  "Thu, 01 Jan 2026 00:02:00 +0000\t<s2@ex>\t"
                  "<s1@ex>\t150\t20\tXref: local comp.ts:2\n"
                  "comp.ts\t3\tRe: Zebra root\tFrank <f@ex>\t"
                  "Thu, 01 Jan 2026 00:09:00 +0000\t<s3@ex>\t"
                  "<s1@ex> <s2@ex>\t100\t10\tXref: local comp.ts:3\n"
                  "comp.ts\t4\tAlpha solo\tAlice <a@ex>\t"
                  "Thu, 01 Jan 2026 00:04:00 +0000\t<s4@ex>\t\t"
                  "900\t30\tXref: local comp.ts:4\n"
                  "comp.ts\t5\tRe: Beta solo\tBob <b@ex>\t"
                  "Thu, 01 Jan 2026 00:05:00 +0000\t<s5@ex>\t\t"
                  "200\t80\tXref: local comp.ts:5\n")))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "import-tsv" tsv
                                  "--server" "local-nntp"
                                  "--db" db)))
              (setq daemon
                    (nnus-test-start-daemon
                     "nnusd-ts" nnusd sock db))
              (let* ((glist (car (nnus-ipc-call "group.list"
                                                '(:max_level 9))))
                     (gid (aref (aref (plist-get glist :rows) 0) 0)))
                (setq buf (nnus-summary-open :group gid :all t
                                             :sort 'date :sync t))
                (with-current-buffer buf
                  (should (= nnus-summary-total 5))
                  (let ((a1 (aref (aref nnus-summary-rows 0) 0))
                        (a2 (aref (aref nnus-summary-rows 1) 0))
                        (a3 (aref (aref nnus-summary-rows 2) 0))
                        (a4 (aref (aref nnus-summary-rows 3) 0))
                        (a5 (aref (aref nnus-summary-rows 4) 0)))
                    ;; Navigate down -> down -> up -> top.
                    (should (= (nnus-summary-down-thread 1) 0))
                    (should (eql (nnus-summary-aid-at-point) a2))
                    ;; Arbitrary-depth collapse on depth-1 node `a2'.
                    (should (nnus-summary-hide-thread))
                    (should (= nnus-summary-total 4))
                    ;; `T s' expands depth-1 node `a2' back.
                    (should (nnus-summary-show-thread))
                    (should (= nnus-summary-total 5))
                    (should (= (nnus-summary-down-thread 1) 0))
                    (should (eql (nnus-summary-aid-at-point) a3))
                    (should (= (nnus-summary-up-thread 1) 0))
                    (should (eql (nnus-summary-aid-at-point) a2))
                    (should (eql (nnus-summary-top-thread) a1))
                    ;; `T H' / `T S' collapse and expand all threads.
                    (should (nnus-summary-hide-all-threads))
                    (should (= nnus-summary-total 3))
                    (should (nnus-summary-show-all-threads))
                    (should (= nnus-summary-total 5))
                    ;; `T n' / `T p' step between thread roots.
                    (should (= (nnus-summary-next-thread 1) 0))
                    (should (eql (nnus-summary-aid-at-point) a4))
                    (should (= (nnus-summary-prev-thread 1) 0))
                    (should (eql (nnus-summary-aid-at-point) a1))
                    ;; `T k' kills subthread, hides it, jumps to `a4'.
                    (should (= (nnus-summary-kill-thread nil) 3))
                    (should (= nnus-summary-total 3))
                    (should (eql (nnus-summary-aid-at-point) a4))
                    ;; `C-u T k' on `a1' expands and restores unread.
                    (nnus-summary-prev-thread 1)
                    (should (eql (nnus-summary-aid-at-point) a1))
                    (should (= (nnus-summary-kill-thread '(4)) 3))
                    (should (= nnus-summary-total 5))
                    ;; Sorting: author asc -> Alice (a4), Bob (a5),
                    ;; Charlie (a1->a2->a3).
                    (nnus-summary-sort-by-author)
                    (should (equal nnus-summary-sort-label "author"))
                    (should (eql (aref (aref nnus-summary-rows 0) 0)
                                 a4))
                    (should (eql (aref (aref nnus-summary-rows 1) 0)
                                 a5))
                    ;; Most recent date desc -> Charlie (09:00),
                    ;; Bob (05:00), Alice (04:00).
                    (nnus-summary-sort-by-most-recent-date)
                    (should (eql (aref (aref nnus-summary-rows 0) 0)
                                 a1))
                    (should (eql (aref (aref nnus-summary-rows 3) 0)
                                 a5))
                    ;; Original restores date asc and clears badge.
                    (nnus-summary-sort-by-original)
                    (should (equal nnus-summary-sort-label ""))
                    ;; `T T' toggles to flat; `T t' rethreads back.
                    (should-not (nnus-summary-toggle-threads))
                    (should (eq nnus-summary-layout-mode 'flat))
                    (nnus-summary-rethread-current)
                    (should (eq nnus-summary-layout-mode 'threaded))))))
          (when (buffer-live-p buf)
            (kill-buffer buf))
          (nnus-ipc-disconnect nil)
          (when (process-live-p daemon)
            (delete-process daemon))
          (ignore-errors (delete-directory dir t))
          (setq display-buffer-alist orig-alist))))))

(ert-deftest nnus-summary-closed-view-ignores-job-done-p ()
  "Verify `job.state' after Summary exit never adopts a nil view."
  (let ((adopted nil)
        (buf (get-buffer-create nnus-summary-buffer-name)))
    (unwind-protect
        (progn
          (with-current-buffer buf
            (setq nnus-summary-view nil
                  nnus-summary-sync-job 77
                  nnus-summary-snap-next 2
                  nnus-summary-status "syncing #77..."))
          (cl-letf (((symbol-function 'nnus-summary-adopt-snap)
                     (lambda (&rest _) (setq adopted t)))
                    ((symbol-function
                      'nnus-summary-repaint-header)
                     #'ignore))
            (nnus-summary-handle-event
             "job.state" '(:job 77 :state "done"))
            (accept-process-output nil 0.05)
            (should-not adopted)))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(ert-deftest nnus-summary-backend-b-commands-and-create-mode-p ()
  "Verify `B m/c/B/DEL/i/I' bindings, async RPCs, and compose buffer."
  ;; Keymap bindings in Summary and delegation from Article.
  (dolist (pair '(("B m" . nnus-summary-move-article)
                  ("B c" . nnus-summary-copy-article)
                  ("B B" . nnus-summary-crosspost-article)
                  ("B DEL" . nnus-summary-delete-article)
                  ("B <delete>" . nnus-summary-delete-article)
                  ("B <backspace>" . nnus-summary-delete-article)
                  ("B i" . nnus-summary-import-article)
                  ("B I" . nnus-summary-create-article)))
    (should (eq (keymap-lookup nnus-summary-mode-map (car pair))
                (cdr pair))))
  (should (eq (keymap-lookup nnus-article-mode-map "B")
              #'nnus-article-read-summary-keys))
  (should (eq (keymap-lookup nnus-summary-create-mode-map "C-c C-c")
              #'nnus-summary-create-submit))
  (should (eq (keymap-lookup nnus-summary-create-mode-map "C-c C-k")
              #'nnus-summary-create-cancel))

  ;; Async RPC dispatch for B m, B c, B B, B DEL, B i, and B I.
  (let ((calls nil)
        (tmp (make-temp-file "nnus-bi-test-" nil ".eml"))
        (sbuf (get-buffer-create nnus-summary-buffer-name)))
    (with-temp-file tmp
      (insert "From: a@example\r\nSubject: Hi\r\n\r\nBody\r\n"))
    (unwind-protect
        (with-current-buffer sbuf
          (nnus-summary-mode)
          (setq nnus-summary-view 11
                nnus-summary-gid 4
                nnus-summary-group-name "INBOX"
                nnus-summary-anchor-aid 101
                nnus-summary-process-count 0)
          (cl-letf (((symbol-function 'nnus-summary-aid-at-point)
                     (lambda () 101))
                    ((symbol-function
                      'nnus-summary-repaint-header)
                     #'ignore)
                    ((symbol-function
                      'nnus-summary-refresh-visible)
                     #'ignore)
                    ((symbol-function 'nnus-ipc-call-async)
                     (lambda (method &optional params cb _err blob)
                       (push (list method params blob) calls)
                       (pcase method
                         ("article.move"
                          (funcall cb '(:moved 1 :target_group "Arc"
                                               :queued_oplog 1)
                                   ""))
                         ("article.copy"
                          (funcall cb '(:copied 1 :target_group "Arc"
                                                :imported_article_id 205
                                                :queued_oplog 1)
                                   ""))
                         ("article.delete"
                          (funcall cb '(:deleted 1 :queued_oplog 1)
                                   ""))))))
            (nnus-summary-move-article nil "local:Arc")
            (should (equal (caar calls) "article.move"))
            (should (equal (plist-get (cadar calls) :to_group)
                           "local:Arc"))

            (nnus-summary-copy-article 2 "local:Arc")
            (should (equal (caar calls) "article.copy"))
            (should-not (plist-get (cadar calls) :crosspost))

            (nnus-summary-crosspost-article nil "mail:Lists")
            (should (equal (caar calls) "article.copy"))
            (should (eq (plist-get (cadar calls) :crosspost) t))

            (nnus-summary-delete-article nil)
            (should (equal (caar calls) "article.delete"))

            (nnus-summary-import-article tmp)
            (should (equal (caar calls) "article.copy"))
            (should (equal (plist-get (cadar calls) :import_file)
                           (expand-file-name tmp)))

            ;; `B I' interactive buffer submit (`C-c C-c') and cancel.
            (nnus-summary-create-article)
            (let ((cbuf (get-buffer "*nnus-create-article*")))
              (should (buffer-live-p cbuf))
              (with-current-buffer cbuf
                (should (derived-mode-p 'nnus-summary-create-mode))
                (insert "Created Subject\n\nHello body")
                (nnus-summary-create-submit))
              (should-not (buffer-live-p cbuf))
              (should (equal (caar calls) "article.copy"))
              (let ((sent-blob (caddr (car calls))))
                (should (stringp sent-blob))
                (should-not (multibyte-string-p sent-blob))
                (should (string-match-p "Created Subject" sent-blob))))

            (set-buffer sbuf)
            (nnus-summary-create-article)
            (let ((cbuf (get-buffer "*nnus-create-article*")))
              (should (buffer-live-p cbuf))
              (with-current-buffer cbuf
                (nnus-summary-create-cancel))
              (should-not (buffer-live-p cbuf)))))
      (ignore-errors (delete-file tmp))
      (when (buffer-live-p sbuf)
        (kill-buffer sbuf))
      (when-let* ((cb (get-buffer "*nnus-create-article*")))
        (kill-buffer cb)))))

(ert-deftest nnus-summary-modern-layouts-slots-and-hotpath-p ()
  "Verify 3 Summary layouts, slots, active bar, deep tree, 0 px calls."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-ipc-remote-wait-policy 'wait-explicit)
         (nnus-summary-scroll-margin 2)
         (nnus-ui-glyph-style 'ascii)
         (all-rows
          (let ((vec (make-vector 70 nil)))
            (dotimes (i 70)
              (let ((depth (cond ((= i 0) 0)
                                 ((= i 1) 1)
                                 ((= i 2) 15)
                                 ((= (mod i 5) 0) 0)
                                 (t 1)))
                    (mc (cond ((= i 0) nnus-mime-class-attachment)
                              ((= i 1) (logior nnus-mime-class-patch
                                               nnus-mime-class-signed))
                              (t 0))))
                (aset vec i
                      (vector (+ 2001 i) depth 0 1
                              (+ 1766000000 (* i 60))
                              42
                              (if (= i 1)
                                  "中文作者测试名字 <zh@example.org>"
                                "Alice <alice@example.org>")
                              (format "Article #%d 中文主题测试" (1+ i))
                              0 mc (* 1024 (1+ i)) 0))))
            vec))
         (buf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("view.open"
                    (cons (list :view 88 :snap 1 :group_id 11
                                :group "gmane.emacs.devel"
                                :server "local"
                                :server_kind "nntp"
                                :group_kind 0
                                :read_only t
                                :total (length all-rows)
                                :unread 70 :unseen 70
                                :ephemeral :false)
                          ""))
                   ("view.window"
                    (let* ((bef (or (plist-get params :before) 20))
                           (aft (or (plist-get params :after) 70))
                           (anc (plist-get params :anchor))
                           (idx (if anc
                                    (max 0 (min 69 (- anc 2001)))
                                  0))
                           (lo (max 0 (- idx bef)))
                           (hi (min 70 (+ idx aft 1)))
                           (sub (cl-subseq all-rows lo hi))
                           (gs (make-vector (length sub) "")))
                      (dotimes (k (length sub))
                        (when (= (+ lo k) 2)
                          (aset gs k "│ │ │ │ │ │ │ │ │ │ │ │ │ │ ├─")))
                      (cons (list :snap 1 :anchor (+ 2001 idx)
                                  :index idx :start_index lo
                                  :total 70 :fallback :false
                                  :rows sub :guides gs)
                            "")))
                   ("view.close"
                    (cons (list :closed t :seen_merged 0) ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (let ((px-calls 0))
            (cl-letf (((symbol-function 'window-body-width)
                       (lambda (&optional _w _p) 80))
                      ((symbol-function 'string-pixel-width)
                       (lambda (&rest _)
                         (setq px-calls (1+ px-calls))
                         0)))
              ;; 1. Threaded layout + sticky two-zone header-line +
              ;;    deep tree compression + active reading gutter.
              (setq buf (nnus-summary-open :group 11 :all t :sync t))
              (with-current-buffer buf
                (should (consp header-line-format))
                (let ((hl (nnus-summary-render-header-line)))
                  (should (string-match-p "Group:" hl))
                  (should (string-match-p "70/70" hl)))
                (let ((txt (buffer-substring-no-properties
                            (point-min) (point-max))))
                  ;; Thread Head contains subject & micro-badges.
                  (should (string-match-p "Article #1" txt))
                  ;; Deep tree depth 15 compresses with `..[13]'.
                  (should (string-match-p "\\.\\.[[]13]" txt)))
                ;; Active reading bar `>' (ASCII) and `┃' (Unicode)
                ;; paints at col 0 while focus overlay starts at bol+1.
                (nnus-summary-set-active-article 2001)
                (should (equal (char-after (line-beginning-position))
                               ?>))
                (let ((ov (car (nnus-summary-s-current-overlays
                                (nnus-summary-st)))))
                  (should (overlayp ov))
                  (should (= (overlay-start ov)
                             (1+ (line-beginning-position)))))
                (let ((nnus-ui-glyph-style 'unicode))
                  (nnus-summary-refresh-buffer buf)
                  (should (equal (char-after (line-beginning-position))
                                 ?┃)))
                ;; Step across 30 rows with 0 `string-pixel-width' calls.
                (dotimes (_ 30)
                  (nnus-summary-next-line 1))
                (should (= nnus-summary-anchor-index 30))
                ;; 2. Flat two-line card layout and single-line layout.
                (let ((nnus-summary-layout-mode 'flat)
                      (nnus-summary-flat-style 'two-line))
                  (nnus-summary-refresh-buffer buf)
                  (let ((txt (buffer-substring-no-properties
                              (point-min) (point-max))))
                    (should (string-match-p "Article #" txt)))
                  (should (nnus-summary-region-aids
                           (point-min) (point-max))))
                (let ((nnus-summary-layout-mode 'flat)
                      (nnus-summary-flat-style 'single-line)
                      (nnus-summary-slot-align 'fixed))
                  (nnus-summary-refresh-buffer buf)
                  (should (string-match-p
                           "Article #"
                           (buffer-substring-no-properties
                            (point-min) (point-max)))))
                ;; 3. Disabled header-line restores in-buffer chrome.
                (let ((nnus-ui-use-header-line nil))
                  (nnus-summary-refresh-buffer buf)
                  (should (null header-line-format))
                  (should (string-match-p
                           "gmane\\.emacs\\.devel"
                           (buffer-substring-no-properties
                            (point-min) (line-end-position)))))))
            (should (= px-calls 0)))
        (when (buffer-live-p buf)
          (kill-buffer buf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-summary-format-pure-edge-cases-p ()
  "Verify `[...]' micro-badges, banners, and TTY zero padding."
  (let* ((row1 (vector 1 0 0 1 1766000000 10 "Alice" "Hello" 0
                       nnus-mime-class-attachment 2048 0))
         (row2 (vector 2 1 0 1 1766000120 10 "Bob" "Re: Hello" 0
                       0 512 0))
         (ctx (list :layout 'thread
                    :rows (vector row1 row2)
                    :guides ["" "└─"]
                    :width 44
                    :gstyle 'ascii
                    :slot-align 'compact
                    :graphic-p nil
                    :entry-padding 0.5
                    :inner-padding 0.3
                    :server-kind "imap"
                    :group-kind 0
                    :read-only nil
                    :active-aid 1
                    :banners
                    (list (cons 'warning
                                (concat "Write-back failed for 3 rows; "
                                        "press M-g to retry.")))
                    :empty-notice nil
                    :now 1766000500
                    :thread-meta (vector [2 2 0] nil)
                    :labels (vector ["alpha" "beta" "gamma"] nil)
                    :recipients nil
                    :revisions nil
                    :updated nil
                    :rsv nil
                    :user-addresses nil))
         (res (nnus-summary-format-viewport ctx))
         (txt (plist-get res :text))
         (spans (plist-get res :row-spans)))
    ;; Banner wraps cleanly within width 44.
    (should (string-match-p "Write-back failed" txt))
    ;; TTY ignores fractional padding (0 padding lines: root=2, child=1).
    (should (= (length spans) 2))
    (should (= (aref (aref spans 0) 4) 2))
    (should (= (aref (aref spans 1) 4) 1))
    ;; `[...]' closing-bracket truncation when labels are tight.
    (let* ((ctx-wide (copy-sequence ctx)))
      (plist-put ctx-wide :layout 'two-line)
      (plist-put ctx-wide :width 36)
      (let ((res2 (nnus-summary-format-viewport ctx-wide)))
        (should (string-match-p "Hello" (plist-get res2 :text)))))))

(ert-deftest nnus-summary-format-padding-and-guide-alignment-p ()
  "Verify GUI single sub-line separators and parent-aligned guides."
  (let* ((r0 (vector 1 0 0 1 1766000000 10 "Richard"
                     "Build CVS" 0 0 2048 0))
         (r1 (vector 2 1 0 1 1766000060 10 "Eli"
                     "Re: Build CVS" 0 0 1024 0))
         (r2 (vector 3 2 nnus-tflag-last-child 1 1766000120 10
                     "Stefan" "Re: Build CVS" 0 0 1024 0))
         (r3 (vector 4 0 0 1 1766000180 10 "Matt"
                     "Second thread" 0 0 512 0))
         (rows (vector r0 r1 r2 r3))
         (guides ["" "├─" "│ └─" ""])
         (ctx (list :layout 'thread
                    :rows rows
                    :guides guides
                    :width 80
                    :gstyle 'unicode
                    :guide-style 'unicode
                    :slot-align 'compact
                    :graphic-p t
                    :entry-padding 0.5
                    :inner-padding 0
                    :server-kind "nntp"
                    :group-kind 0
                    :active-aid nil
                    :banners nil
                    :empty-notice nil
                    :now 1766000500
                    :thread-meta (vector [3 3 0] nil nil [1 1 0])
                    :labels nil :recipients nil :revisions nil
                    :updated nil :rsv nil :user-addresses nil))
         (res (nnus-summary-format-viewport ctx))
         (txt (plist-get res :text))
         (spans (plist-get res :row-spans))
         (lines (split-string txt "\n" nil)))
    ;; Row 0 starts immediately with no leading blank separator; no
    ;; trailing separator after row 3; exactly 1 separator between
    ;; thread 1 (r0..r2) and thread 2 (r3), using face `:height 0.5'.
    (should-not (string-empty-p (nth 0 lines)))
    (should (= (aref (aref spans 0) 4) 2))
    (should (= (aref (aref spans 1) 4) 1))
    (should (= (aref (aref spans 2) 4) 1))
    (should (= (aref (aref spans 3) 4) 2.5))
    (let ((sep-pos (aref (aref spans 3) 0)))
      (should (equal (aref txt sep-pos) ?\n))
      (should (equal (get-text-property sep-pos 'face txt)
                     '(:height 0.5)))
      (should-not (get-text-property sep-pos 'line-height txt)))
    ;; Depth-2 `└' aligns directly beneath depth-1 author `Eli' (+3).
    (let ((l-r1 (nth 2 lines))
          (l-r2 (nth 3 lines)))
      (should (string-match-p "├─ Eli" l-r1))
      (should (string-match-p "│  └─ Stefan" l-r2))
      (should (= (+ (string-match "├─ " l-r1) 3)
                 (string-match "└─ " l-r2))))
    ;; Compact guide style uses 2-col steps so `└' aligns at +2.
    (let* ((cctx (append (list :guide-style 'compact) ctx))
           (cres (nnus-summary-format-viewport cctx))
           (clines (split-string (plist-get cres :text) "\n" nil)))
      (should (string-match-p "├ Eli" (nth 2 clines)))
      (should (string-match-p "│ └ Stefan" (nth 3 clines)))
      (should (= (+ (string-match "├ " (nth 2 clines)) 2)
                 (string-match "└ " (nth 3 clines)))))
    ;; Flat `two-line' emits single inter-card separator (0 before r0).
    (let* ((fctx (append (list :layout 'two-line) ctx))
           (fres (nnus-summary-format-viewport fctx))
           (fspans (plist-get fres :row-spans)))
      (should (= (aref (aref fspans 0) 4) 2))
      (should (= (aref (aref fspans 1) 4) 2.5))
      (should (= (aref (aref fspans 3) 4) 2.5)))))

(ert-deftest nnus-summary-show-index-requests-full-page-cache-p ()
  "Verify scrolling from sparse rows into dense rows requests `page-h'."
  (let ((buf (get-buffer-create "*nnus-sum-cache-test*"))
        (row [1000 0 0 1 1 1 "A" "S" 0 0 100 0])
        (fetched nil))
    (unwind-protect
        (with-current-buffer buf
          (nnus-summary-mode)
          (setq nnus-summary-view 7
                nnus-summary-snap 1
                nnus-summary-total 100
                nnus-summary-start-index 0
                nnus-summary-anchor-index 5
                nnus-summary-anchor-aid 1005
                nnus-summary-rows (make-vector 8 row))
          ;; Cache only covers 0..14 (short tail for a 25-line window).
          (nnus-summary-cache-put
           (list :snap 1 :start 0 :end 14 :total 100
                 :rows (make-vector 14 row)))
          (cl-letf (((symbol-function 'nnus-summary-page-height)
                     (lambda () 25))
                    ((symbol-function 'nnus-summary-fetch-and-cache)
                     (lambda (&rest args)
                       (setq fetched args)
                       (list :snap 1 :start 5 :end 55 :total 100
                             :index 10 :anchor 1010
                             :rows (make-vector 50 row))))
                    ((symbol-function 'nnus-summary-apply-slice)
                     #'ignore))
            ;; Stepping to index 10 needs up to 5+25=30 > 14, so it
            ;; must miss the short cache tail and fetch a fresh slice.
            (nnus-summary-show-index 10 5)
            (should fetched)))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(ert-deftest nnus-summary-live-daemon-projections-p ()
  "End-to-end 12-column Summary projections against live `nnusd'."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live Summary projections test")
      (let* ((dir (make-temp-file "nnus-sum-proj-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (atom (expand-file-name "feed.atom" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (nnus-ui-use-header-line t)
             (nnus-ui-glyph-style 'ascii)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
             (daemon nil))
        (unwind-protect
            (cl-letf (((symbol-function 'window-body-width)
                       (lambda (&optional _w _p) 96)))
              (with-temp-file tsv
                (insert
                 (concat
                  "comp.proj\t1\tInitial Topic\tAlice <a@ex>\t"
                  "Thu, 01 Jan 2026 00:00:00 +0000\t<p1@ex>\t\t"
                  "2048\t12\tXref: local comp.proj:1\n"
                  "comp.proj\t2\tRe: Initial Topic\tBob <b@ex>\t"
                  "Thu, 01 Jan 2026 00:01:00 +0000\t<p2@ex>\t<p1@ex>\t"
                  "1024\t8\tXref: local comp.proj:2\n"
                  "comp.proj\t3\tRenamed Branch\tCarol <c@ex>\t"
                  "Thu, 01 Jan 2026 00:02:00 +0000\t<p3@ex>\t"
                  "<p1@ex> <p2@ex>\t3072\t16\tXref: local comp.proj:3\n")))
              (with-temp-file atom
                (insert
                 (concat
                  "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n"
                  "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n"
                  "  <title>Proj Atom</title>\n"
                  "  <id>urn:uuid:proj-atom</id>\n"
                  "  <updated>2026-01-01T00:00:00Z</updated>\n"
                  "  <entry>\n"
                  "    <title>Feed Story</title>\n"
                  "    <id>proj-item-1</id>\n"
                  "    <author><name>Dana</name></author>\n"
                  "    <link href=\"https://example.org/story/1\"/>\n"
                  "    <updated>2026-01-01T01:00:00Z</updated>\n"
                  "    <content type=\"html\">"
                  "&lt;p&gt;ProjectionNeedleAlpha&lt;/p&gt;</content>\n"
                  "  </entry>\n"
                  "</feed>\n")))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "import-tsv" tsv
                                  "--server" "local-nntp"
                                  "--db" db)))
              (setq daemon
                    (nnus-test-start-daemon
                     "nnusd-proj" nnusd sock db))
              ;; 1. Threaded NNTP: 12-col bytes/xflags, changed subject,
              ;;    paired uncollapsed thread_meta, read-only header.
              (let ((sbuf (nnus-summary-open :group 1 :all t :sync t)))
                (with-current-buffer sbuf
                  (should (= nnus-summary-total 3))
                  (should (= (length (aref nnus-summary-rows 0)) 12))
                  (should (= (nnus-summary-row-bytes
                              (aref nnus-summary-rows 0))
                             2048))
                  (should (/= (logand (nnus-summary-row-xflags
                                       (aref nnus-summary-rows 2))
                                      nnus-xflag-subject-changed)
                              0))
                  (let ((txt (buffer-substring-no-properties
                              (point-min) (point-max)))
                        (hl (nnus-summary-render-header-line)))
                    (should (string-match-p "3/3" txt))
                    (should (string-match-p "Renamed Branch" txt))
                    (should (string-match-p "2\\.0K" txt))
                    (should (string-match-p "Group:" hl))
                    (should (string-match-p "read-only" hl)))
                  ;; Collapse root and mark read: header reflects 3/3.
                  (nnus-summary-hide-thread)
                  (should (= nnus-summary-total 1))
                  (should (string-match-p
                           "\\[\\+\\]3/3"
                           (buffer-substring-no-properties
                            (point-min) (point-max))))
                  (nnus-summary-exit-no-update)))
              ;; 2. Feed group: add file:// Atom, edit for v2 revision,
              ;;    open flat two-line and verify Feed:/[v2*]/URL/upd.
              (let* ((add (car (nnus-ipc-call
                                "feed.add"
                                (list :url (concat "file://" atom)
                                      :sync t))))
                     (fgid (plist-get add :group_id)))
                (should (integerp fgid))
                (with-temp-file atom
                  (insert
                   (concat
                    "<?xml version=\"1.0\" encoding=\"utf-8\"?>\n"
                    "<feed xmlns=\"http://www.w3.org/2005/Atom\">\n"
                    "  <title>Proj Atom</title>\n"
                    "  <id>urn:uuid:proj-atom</id>\n"
                    "  <updated>2026-01-02T00:00:00Z</updated>\n"
                    "  <entry>\n"
                    "    <title>Feed Story Edited</title>\n"
                    "    <id>proj-item-1</id>\n"
                    "    <author><name>Dana</name></author>\n"
                    "    <link href=\"https://example.org/story/1\"/>\n"
                    "    <updated>2026-01-02T01:00:00Z</updated>\n"
                    "    <content type=\"html\">"
                    "&lt;p&gt;ProjectionNeedleBeta&lt;/p&gt;</content>\n"
                    "  </entry>\n"
                    "</feed>\n")))
                (let* ((sn (car (nnus-ipc-call
                                 "sync.now"
                                 (list :groups (vector fgid)))))
                       (sjob (plist-get sn :job)))
                  (when sjob
                    (nnus-ipc-wait-jobs sjob 10.0 "Feed sync")))
                (let ((fbuf (nnus-summary-open
                             :group fgid :all t :mode 'flat :sync t)))
                  (with-current-buffer fbuf
                    (let ((txt (buffer-substring-no-properties
                                (point-min) (point-max)))
                          (hl (nnus-summary-render-header-line)))
                      (should (string-match-p "Feed:" hl))
                      (should (string-match-p "Update:" hl))
                      (should (string-match-p "\\[v2\\*\\]" txt))
                      (should (string-match-p "https://example\\.org"
                                              txt)))
                    (nnus-summary-exit-no-update))))
              ;; 3. Search view: BM25 100% + Query: header + origin.
              (let ((deadline (+ (float-time) 5.0))
                    (qbuf nil))
                (while (and (null qbuf) (< (float-time) deadline))
                  (let ((b (nnus-summary-open-search
                            "ProjectionNeedleBeta" :sync t)))
                    (if (> (buffer-local-value 'nnus-summary-total b) 0)
                        (setq qbuf b)
                      (with-current-buffer b
                        (nnus-summary-exit-no-update))
                      (sleep-for 0.1))))
                (should (buffer-live-p qbuf))
                (with-current-buffer qbuf
                  (let ((txt (buffer-substring-no-properties
                              (point-min) (point-max)))
                        (hl (nnus-summary-render-header-line)))
                    (should (string-match-p "Query:" hl))
                    (should (string-match-p "BM25 100%" txt))
                    (should (string-match-p "Proj Atom" txt)))
                  (nnus-summary-exit-no-update))))
          (nnus-ipc-close-connection)
          (setq display-buffer-alist orig-alist)
          (nnus-test-stop-daemon daemon)
          (ignore-errors (delete-directory dir t)))))))

(ert-deftest nnus-summary-scroll-down-snap-change-repaints-meta-p ()
  "Verify downward scroll repaints retained rows when snapshot advances."
  (with-temp-buffer
    (nnus-summary-mode)
    (let* ((nnus-ui-use-header-line t)
           (nnus-summary-layout-mode 'threaded)
           (nnus-summary-snap 1)
           (rows
            (vector
             [100 0 0 1 1700000000 10 "Alice" "Thread 0" 0 0 512 0]
             [101 0 0 1 1700000001 10 "Bob" "Thread 1" 0 0 512 0]
             [102 0 0 1 1700000002 10 "Cara" "Thread 2" 0 0 512 0]
             [103 0 0 1 1700000003 10 "Dan" "Thread 3" 0 0 512 0]
             [104 0 0 1 1700000004 10 "Eve" "Thread 4" 0 0 512 0]
             [105 0 0 1 1700000005 10 "Fay" "Thread 5" 0 0 512 0]
             [106 0 0 1 1700000006 10 "Gus" "Thread 6" 0 0 512 0]))
           (tmeta1 (vector [1 1 0] [1 1 0] [3 5 0] [1 1 0]
                           [1 1 0] [1 1 0] [1 1 0]))
           (tmeta2 (vector [1 1 0] [1 1 0] [0 5 0] [1 1 0]
                           [1 1 0] [1 1 0] [1 1 0]))
           (slice1 (list :total 7 :start 0 :rows rows
                         :thread-meta tmeta1))
           (slice2 (list :total 7 :start 0 :rows rows
                         :thread-meta tmeta2)))
      (textui-open (buffer-name)
                   (lambda (_w)
                     (list (list :type 'nnus-summary-rows))))
      (set-window-buffer (selected-window) (current-buffer))
      (setq-local textui--last-width
                  (max 0 (1- (window-body-width (selected-window)))))
      (nnus-summary-apply-slice slice1 0 12 0)
      (should (string-match-p "3/5" (buffer-string)))
      ;; Snapshot advances and row 2's unread count changes 3/5 -> 0/5
      ;; concurrently with a 1-row downward scroll.
      (setq nnus-summary-snap 2)
      (nnus-summary-apply-slice slice2 1 12 1)
      (should (string-match-p "0/5" (buffer-string)))
      (should-not (string-match-p "3/5" (buffer-string))))))

(provide 'nnus-summary-tests)
;;; nnus-summary-tests.el ends here
