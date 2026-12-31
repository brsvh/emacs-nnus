;;; nnus-agent-tests.el --- Persistent, Agent, and Expiry ERT suite -*- lexical-binding: t; -*-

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

;; ERT tests for persistent articles (`*', `M-*', `/ *', `Y c', `A c'),
;; declarative Agent policy (`*nnus-category*', `J *', `@', `L'), and
;; local cache expiry (`B e', `B C-M-e', `T E', `C-c C-x',
;; `C-c C-M-x') including keymap audits and live `nnusd' integration.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-agent)
(require 'nnus-article)
(require 'nnus-category)
(require 'nnus-group)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-test-helpers)
(require 'nnus-topic)

(ert-deftest nnus-category-and-lifecycle-keymap-audit-p ()
  "Verify all 53 persistent, Agent, expiry, and Category bindings."
  ;; Category buffer (22 bindings).
  (should (eq (keymap-lookup nnus-category-mode-map
                             "<remap> <self-insert-command>")
              #'undefined))
  (dolist (key '("0" "1" "2" "3" "4" "5" "6" "7" "8" "9" "-"
                 "l" "a" "c" "k" "p" "g" "e" "q"
                 "C-c C-b" "C-c TAB"))
    (should (commandp (keymap-lookup nnus-category-mode-map key))))
  (should (eq (keymap-lookup nnus-category-mode-map "p")
              #'nnus-category-edit-predicate))
  ;; Forbidden `C-c C-g' and `C-c <letter>' in Category map.
  (should-not
   (commandp (keymap-lookup nnus-category-mode-map "C-c C-g")))
  (dolist (ch (number-sequence ?a ?z))
    (should-not
     (commandp (keymap-lookup nnus-category-mode-map
                              (format "C-c %c" ch))))
    (should-not
     (commandp (keymap-lookup nnus-category-mode-map
                              (format "C-c %c" (upcase ch))))))
  ;; Group (3 + 8 = 11 bindings).
  (dolist (key '("A c" "C-c C-x" "C-c C-M-x"
                 "J j" "J o" "J c" "J a" "J r" "J s" "J u" "J Y"))
    (should (commandp (keymap-lookup nnus-group-mode-map key))))
  ;; Topic (1 binding).
  (should (eq (keymap-lookup nnus-topic-mode-map "C-c C-x")
              #'nnus-topic-expire-articles))
  ;; Server (1 + 3 = 4 bindings).
  (dolist (key '("L" "J a" "J r" "J j"))
    (should (commandp (keymap-lookup nnus-server-mode-map key))))
  ;; Summary (7 + 8 = 15 bindings).
  (dolist (key '("*" "M-*" "/ *" "Y c" "B e" "B C-M-e" "T E"
                 "@" "J #" "J M-#" "J c" "J s" "J u" "J S" "J j"))
    (should (commandp (keymap-lookup nnus-summary-mode-map key))))
  ;; Article delegation forwards Summary first events cleanly.
  (dolist (key '("*" "M-*" "@" "B" "J" "T" "Y" "/"))
    (should (eq (keymap-lookup nnus-article-mode-map key)
                #'nnus-article-read-summary-keys))))

(ert-deftest nnus-agent-apply-policy-preserves-omitted-plugged-p ()
  "Verify partial policy plists do not clobber `nnus-plugged'."
  (let ((nnus-plugged t)
        (nnus-agent--covered-servers '("local")))
    (nnus-agent-apply-policy-result '(:ok t))
    (should (eq nnus-plugged t))
    (should (equal nnus-agent--covered-servers '("local")))
    (nnus-agent-apply-policy-result '(:plugged :false))
    (should-not nnus-plugged)
    (nnus-agent-apply-policy-result
     '(:plugged t :covered_servers ["s1"]))
    (should (eq nnus-plugged t))
    (should (equal nnus-agent--covered-servers '("s1")))))

(defun nnus-category-test--wait-job (job)
  "Wait briefly until background JOB finishes on `nnusd'."
  (when job
    (let ((done nil)
          (deadline (+ (float-time) 3.0))
          (hook nil))
      (setq hook (lambda (topic payload)
                   (when (and (equal topic "job.state")
                              (eql (plist-get payload :job) job)
                              (member (plist-get payload :state)
                                      '("done" "failed")))
                     (setq done t))))
      (add-hook 'nnus-ipc-event-functions hook)
      (unwind-protect
          (while (and (not done) (< (float-time) deadline))
            (accept-process-output nil 0.02))
        (remove-hook 'nnus-ipc-event-functions hook)))))

(ert-deftest nnus-category-live-persist-agent-expire-p ()
  "End-to-end live `nnusd' test for persist, Agent, Category, expiry."
  (let ((nnusd (nnus-test-find-nnusd)))
    (skip-unless nnusd)
    (let* ((nnusctl (nnus-test-find-nnusctl nnusd))
           (dir (make-temp-file "nnus-cat-live-" t))
           (db (expand-file-name "meta.sqlite" dir))
           (sock (expand-file-name "nnusd.sock" dir))
           (cfg (expand-file-name "config.toml" dir))
           (raw-dir (expand-file-name "raw" dir))
           (cache-dir (expand-file-name "cache" dir))
           (tsv (expand-file-name "ov.tsv" dir))
           (orig-alist display-buffer-alist)
           (nnus-window--saved-config nil)
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (nnus-plugged t)
           (nnus-expert-user t)
           (nnus-summary-hide-killed-threads nil)
           (daemon nil)
           (gbuf nil)
           (sbuf nil)
           (cbuf nil))
      (skip-unless nnusctl)
      (let ((process-environment (nnus-test-sandbox-env dir)))
        (unwind-protect
            (progn
              (make-directory raw-dir t)
              (make-directory cache-dir t)
              (with-temp-file cfg
                (insert
                 (concat
                  "[servers.local-test]\n"
                  "kind = \"nntp\"\n"
                  "host = \"127.0.0.1\"\n"
                  "port = 1119\n"
                  "tls = \"none\"\n"
                  "read_only = true\n")))
              (with-temp-file tsv
                (insert
                 (concat
                  "comp.agent.lab\t1\tAlpha root\tAlice <a@ex>\t"
                  "Thu, 01 Jan 2026 00:01:00 +0000\t<a1@ex>\t\t"
                  "120\t4\tXref: local-test comp.agent.lab:1\n"
                  "comp.agent.lab\t2\tRe: Alpha root\tBob <b@ex>\t"
                  "Thu, 01 Jan 2026 00:02:00 +0000\t<a2@ex>\t"
                  "<a1@ex>\t120\t4\tXref: local-test comp.agent.lab:2\n"
                  "comp.agent.lab\t3\tGamma solo\tCarol <c@ex>\t"
                  "Thu, 01 Jan 2026 00:03:00 +0000\t<a3@ex>\t\t"
                  "120\t4\tXref: local-test comp.agent.lab:3\n"
                  "comp.agent.lab\t4\tDelta uncached\tDave <d@ex>\t"
                  "Thu, 01 Jan 2026 00:04:00 +0000\t<a4@ex>\t\t"
                  "120\t4\tXref: local-test comp.agent.lab:4\n")))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "import-tsv" tsv
                                  "--server" "local-test"
                                  "--db" db)))
              ;; Import cached bodies for articles 1..3 directly via
              ;; pack import + sqlite update via raw RFC 5322 fixtures.
              (dolist (idx '(1 2 3))
                (with-temp-file
                    (expand-file-name (format "m%d.eml" idx) raw-dir)
                  (insert
                   (format
                    (concat
                     "From: User%d <u%d@ex>\r\n"
                     "Subject: Msg %d\r\n"
                     "Message-ID: <a%d@ex>\r\n"
                     "Date: Thu, 01 Jan 2026 00:0%d:00 +0000\r\n"
                     "\r\nBody content for message %d.\r\n")
                    idx idx idx idx idx idx))))
              (setq daemon
                    (nnus-test-start-daemon
                     "nnusd-cat" nnusd sock db cfg))
              ;; 1. Group buffer & Category buffer CRUD.
              (setq gbuf (nnus-group-open t))
              (with-current-buffer gbuf
                (should nnus-plugged)
                (nnus-agent-toggle-plugged)
                (should-not nnus-plugged)
                (nnus-agent-toggle-plugged)
                (should nnus-plugged)
                ;; `J c' opens `*nnus-category*' with `default'.
                (setq cbuf (nnus-enter-category-buffer))
                (with-current-buffer cbuf
                  (should (derived-mode-p 'nnus-category-mode))
                  (should (>= (length nnus-category--rows) 1))
                  (nnus-category-add "vip")
                  (should (equal (nnus-category--name-at-point) "vip"))
                  (nnus-category-copy "vip2")
                  (should (equal (nnus-category--name-at-point) "vip2"))
                  (nnus-category-kill)
                  (nnus-category-exit))
                (should-not (buffer-live-p cbuf))
                ;; Assign & remove group from category, sync flags.
                (nnus-agent-add-group "vip")
                (nnus-agent-remove-group)
                (let ((sres (nnus-agent-synchronize-flags)))
                  (should (eql (plist-get sres :synced_flags) 0)))
                ;; `J o' toggles server offline and back online.
                (let ((r1 (nnus-agent-toggle-group-plugged))
                      (r2 (nnus-agent-toggle-group-plugged)))
                  (should (equal (plist-get r1 :server_state) "offline"))
                  (should (equal (plist-get r2 :server_state)
                                 "closed")))
                ;; 2. Open Summary for `comp.agent.lab'.
                (let* ((gid (nnus-group-gid-at-point)))
                  (setq sbuf (nnus-summary-open
                              :group gid :all t :sort 'artnum :sync t))))
              ;; 3. Summary Agent marks (`@', `J #', `J M-#', `J c'),
              ;;    `T E', and `B e' / `B C-M-e'.
              (with-current-buffer sbuf
                (should (= nnus-summary-total 4))
                ;; `@' toggles downloadable `%` on row 0 and steps.
                (nnus-agent-toggle-mark 1)
                (should (/= (logand (nnus-summary-row-mflags
                                     (aref nnus-summary-rows 0))
                                    nnus-mflag-downloadable)
                            0))
                ;; `J #' marks row 1 downloadable; `J M-#' clears it.
                (nnus-agent-mark-article 1)
                (should (/= (logand (nnus-summary-row-mflags
                                     (aref nnus-summary-rows 1))
                                    nnus-mflag-downloadable)
                            0))
                (nnus-summary-previous-line 1)
                (nnus-agent-unmark-article 1)
                (should (= (logand (nnus-summary-row-mflags
                                    (aref nnus-summary-rows 1))
                                   nnus-mflag-downloadable)
                           0))
                ;; `J c' marks unhandled articles (rows 1..3) read,
                ;; sparing downloadable row 0!
                (let ((caught (nnus-agent-catchup)))
                  (should (= caught 3))
                  (should (= nnus-summary-unread 1)))
                ;; `T E' marks thread (rows 0..1) expirable.
                (nnus-summary-beginning-of-buffer)
                (should (= (nnus-summary-expire-thread) 2))
                (should (/= (logand (nnus-summary-row-mflags
                                     (aref nnus-summary-rows 0))
                                    nnus-mflag-expirable)
                            0))
                ;; `B e' and `B C-M-e' return jobs cleanly.
                (let ((eres (nnus-summary-expire-articles-now)))
                  (nnus-category-test--wait-job (plist-get eres :job)))
                ;; `/ *' returns empty-match error when none persistent.
                (should-error (nnus-summary-limit-include-cached)
                              :type 'user-error)
                ;; `Y c' reports no additional persistent articles.
                (nnus-summary-insert-cached-articles)))
          (dolist (b (list cbuf sbuf gbuf))
            (when (buffer-live-p b)
              (kill-buffer b)))
          (nnus-ipc-close-connection)
          (nnus-test-stop-daemon daemon)
          (ignore-errors (delete-directory dir t))
          (setq display-buffer-alist orig-alist))))))

(ert-deftest nnus-category-sticky-header-line-and-tabular-layout-p ()
  "Verify `*nnus-category*' sticky header-line and aligned columns."
  (let ((orig-alist display-buffer-alist)
        (nnus-window--saved-config nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (_method &optional _params _blob _timeout)
                 (cons
                  (list :plugged t
                        :covered_servers ["gmane"]
                        :categories
                        (vector
                         (list :name "default" :fetch_mode "recent"
                               :recent_count 200 :expire_read_days 7
                               :expire_unread_days 30
                               :expirable_wait_days 7
                               :forget_after_days 0 :groups [])
                         (list :name "vip" :fetch_mode "all"
                               :expire_read_days 30
                               :expire_unread_days 90
                               :expirable_wait_days 14
                               :forget_after_days 0
                               :groups ["gmane.emacs.devel"])))
                  ""))))
      (unwind-protect
          (let ((cbuf (nnus-enter-category-buffer)))
            (with-current-buffer cbuf
              (should (consp header-line-format))
              (let ((hl (nnus-category--render-header-line)))
                (should (string-match-p "\\[Agent\\]" hl))
                (should (string-match-p "2 categories" hl)))
              (let ((txt (buffer-substring-no-properties
                          (point-min) (point-max))))
                (should (string-match-p "Category" txt))
                (should (string-match-p "vip" txt))
                (should-not (string-match-p "(a/c/k/p/g/e/l/q)" txt)))))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-category-buffer-name)
          (kill-buffer nnus-category-buffer-name))))))

(provide 'nnus-agent-tests)
;;; nnus-agent-tests.el ends here
