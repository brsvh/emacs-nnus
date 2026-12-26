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
  ;; Summary bindings (33) plus virtual-scroll remaps.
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
                 "Y g" "C-x C-s" "Z R" "M-g" "Z G" "Z s"
                 "q" "Z Z" "Z Q" "Q" "Z E" "Z N" "Z P"))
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
  "Verify Gnus-aligned prefix and `nnus-large-newsgroup' prompting."
  ;; Default thresholds align with Gnus (200).
  (should (= nnus-large-newsgroup 200))
  (should (= nnus-large-ephemeral-newsgroup 200))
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
                         (logior nnus-summary--mflag-unread
                                 nnus-summary--mflag-unseen)
                       nnus-summary--mflag-unseen)))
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
                                :gid 7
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
                                     :key #'nnus-summary--row-aid)
                                    0))
                               ((equal at "last") (1- total))
                               (t 0)))
                             (start (max 0 (- idx bef)))
                             (end (min total (+ idx 1 aft)))
                             (sub (cl-subseq all-rows start end))
                             (guides (make-vector (length sub) "")))
                        (cons (list :snap req-snap
                                    :anchor (nnus-summary--row-aid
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
                                      :key #'nnus-summary--row-aid)
                                     0))
                           (nidx (max 0 (min (1- (length all-rows))
                                             (+ fidx (* 2 dir))))))
                      (cons (list :aid (nnus-summary--row-aid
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
            (setq buf (nnus-summary-open :group 7 :all t))
            (with-current-buffer buf
              (should (= nnus-summary--total 120))
              (should (= nnus-summary--anchor-index 0))
              (should (= window-rpcs 1))
              ;; Scrolling within prefetched slice uses 0 extra RPCs.
              (nnus-summary-next-line 5)
              (should (= nnus-summary--anchor-index 5))
              (should (= window-rpcs 1))
              ;; Simulate `view.grew': viewport stays motionless,
              ;; header badge records `+3 new'.
              (let ((old-aid nnus-summary--anchor-aid)
                    (old-snap nnus-summary--snap))
                (setq cur-snap 2)
                (nnus-summary--handle-event
                 "view.grew"
                 (list :view 42 :snap_next 2 :pending 3))
                (should (= nnus-summary--snap old-snap))
                (should (= nnus-summary--snap-next 2))
                (should (= nnus-summary--pending-new 3))
                (should (= nnus-summary--anchor-aid old-aid)))
              ;; Expire snap 1 on daemon and jump to end -> auto-retries
              ;; with `current_snap = 3' without error!
              (setq cur-snap 3
                    min-snap 2)
              (nnus-summary-end-of-buffer)
              (should (= nnus-summary--snap 3))
              (should (= nnus-summary--anchor-index 119))
              ;; Verify rows remain rendered after in-place viewport
              ;; refreshes (adjacent `r-to'/`f-from' markers must not
              ;; collide and erase the rows region).
              (should (nnus-summary--refresh-viewport-in-place))
              (should (= (count-lines (point-min) (point-max))
                         (+ 2 (length nnus-summary--rows))))
              (should (nnus-summary--first-row-pos))
              (should (nnus-summary--goto-index-in-buffer 119))
              (should (= (nnus-summary--aid-at-point) 1120))
              (should (string-match-p "Subject #120"
                                      (buffer-substring-no-properties
                                       (point-min) (point-max))))
              ;; Repeat in-place refresh a second time to verify stable
              ;; markers across consecutive fast-path scrolls.
              (should (nnus-summary--refresh-viewport-in-place))
              (should (= (count-lines (point-min) (point-max))
                         (+ 2 (length nnus-summary--rows))))
              ;; `M-p' navigates unread backward.
              (nnus-summary-prev-unread-subject 1)
              (should (= nnus-summary--anchor-index 117))
              ;; `Q' exits with `merge_seen = :false'.
              (nnus-summary-exit-no-update))
            (should (eq (plist-get (car close-calls) :merge_seen)
                        :false))
            ;; Reopen and exit with `q' -> `merge_seen = t'.
            (setq buf (nnus-summary-open :group 7 :all t))
            (with-current-buffer buf
              (nnus-summary-exit))
            (should (eq (plist-get (car close-calls) :merge_seen) t)))
        (when (buffer-live-p buf)
          (kill-buffer buf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-summary-live-daemon-enter-scroll-and-seen-p ()
  "End-to-end Summary view test against a live `nnusd' daemon."
  (let* ((nnusd (getenv "NNUSD_BIN"))
         (nnusctl (or (getenv "NNUSCTL_BIN")
                      (and nnusd
                           (expand-file-name
                            "nnusctl"
                            (file-name-directory nnusd))))))
    (if (not (and nnusd (file-executable-p nnusd)
                  nnusctl (file-executable-p nnusctl)))
        (ert-skip "Set NNUSD_BIN to run live Summary daemon test")
      (let* ((dir (make-temp-file "nnus-sum-live-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-socket-file sock)
             (nnus-large-newsgroup nil)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment
              (cons (format "XDG_STATE_HOME=%s" dir)
                    (cons (format "XDG_DATA_HOME=%s" dir)
                          (cl-remove-if
                           (lambda (s)
                             (string-prefix-p "XDG_RUNTIME_DIR=" s))
                           process-environment))))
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
                    (start-process "nnusd-sum" nil nnusd
                                   "--foreground"
                                   "--socket" sock
                                   "--db" db))
              (let ((deadline (+ (float-time) 5.0))
                    (ready nil))
                (while (and (not ready)
                            (process-live-p daemon)
                            (< (float-time) deadline))
                  (if (file-exists-p sock)
                      (condition-case nil
                          (let ((probe (make-network-process
                                        :name "nnus-sum-probe"
                                        :family 'local
                                        :service sock
                                        :noquery t)))
                            (delete-process probe)
                            (setq ready t))
                        (file-error (sleep-for 0.02)))
                    (sleep-for 0.02)))
                (should ready))
              (let ((gbuf (nnus-group-open t)))
                (with-current-buffer gbuf
                  (should (nnus-group-select-group)))
                (let ((sbuf (get-buffer nnus-summary-buffer-name)))
                  (should (buffer-live-p sbuf))
                  (with-current-buffer sbuf
                    (should (= nnus-summary--total 40))
                    (should (= nnus-summary--unseen 40))
                    (nnus-summary-next-line 10)
                    (should (= nnus-summary--anchor-index 10))
                    (nnus-summary-goto-subject 35)
                    (should (= nnus-summary--anchor-index 34))
                    (nnus-summary-exit)))
                ;; Reopen: `mark[seen]' merged -> unseen == 0.
                (with-current-buffer gbuf
                  (should (nnus-group-select-group)))
                (let ((sbuf2 (get-buffer nnus-summary-buffer-name)))
                  (should (buffer-live-p sbuf2))
                  (with-current-buffer sbuf2
                    (should (= nnus-summary--unseen 0))
                    (nnus-summary-exit-no-update)))
                (when (buffer-live-p gbuf)
                  (with-current-buffer gbuf
                    (nnus-group-exit)))))
          (nnus-ipc-close-connection)
          (setq display-buffer-alist orig-alist)
          (when (and daemon (process-live-p daemon))
            (signal-process daemon 'SIGTERM)
            (let ((deadline (+ (float-time) 2.0)))
              (while (and (process-live-p daemon)
                          (< (float-time) deadline))
                (sleep-for 0.02)))
            (when (process-live-p daemon)
              (delete-process daemon)))
          (ignore-errors (delete-directory dir t)))))))

(provide 'nnus-summary-tests)
;;; nnus-summary-tests.el ends here
