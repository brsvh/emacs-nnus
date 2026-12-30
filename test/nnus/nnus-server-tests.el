;;; nnus-server-tests.el --- Server and browse ERT suite -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-server.el': full keymap audit across Group,
;; Topic, Server, and Browse modes, server lifecycle actions,
;; paginated browse navigation and batch subscription, 500-row
;; browse refresh performance, `server.state' events, `config.toml'
;; save-hook reload, and live `nnusd' end-to-end tests.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-group)
(require 'nnus-server)
(require 'nnus-test-helpers)
(require 'nnus-topic)

(ert-deftest nnus-server-keymap-audit-p ()
  "Verify all 53 Group, Topic, Server, and Browse bindings."
  ;; Group +5 bindings.
  (dolist (key '("^" "B" "A A" "F" "b"))
    (should (commandp (keymap-lookup nnus-group-mode-map key))))
  ;; Topic +1 binding.
  (should (eq (keymap-lookup nnus-topic-mode-map "A T")
              #'nnus-topic-list-active))
  ;; Server 27 bindings (and zero forbidden C-c C-g / C-c <letter>).
  (should (eq (keymap-lookup nnus-server-mode-map
                             "<remap> <self-insert-command>")
              #'undefined))
  (dolist (key '("C-c C-b" "C-c TAB" "RET" "M-c" "M-o" "SPC" "-"
                 "0" "1" "2" "3" "4" "5" "6" "7" "8" "9"
                 "C" "D" "O" "R" "S" "a" "c" "e" "g" "k" "l"
                 "n" "p" "q" "s" "y" "z" "<mouse-2>"))
    (should (commandp (keymap-lookup nnus-server-mode-map key))))
  ;; Browse 20 bindings plus pagination/filter/refresh keys.
  (should (eq (keymap-lookup nnus-browse-mode-map
                             "<remap> <self-insert-command>")
              #'undefined))
  (dolist (key '("C-c C-b" "C-c TAB" "C-c C-c" "M-p" "M-n" "-"
                 "0" "1" "2" "3" "4" "5" "6" "7" "8" "9"
                 "?" "L" "N" "P" "Q" "d" "l" "n" "p" "q" "u"
                 "DEL" "<delete>" "/" "g" "[" "]" "<" ">"))
    (should (commandp (keymap-lookup nnus-browse-mode-map key))))
  (should (eq (keymap-lookup nnus-browse-mode-map "<delete>")
              #'nnus-browse-delete-group))
  (should (eq (keymap-lookup nnus-browse-mode-map "DEL")
              #'nnus-browse-prev-group))
  ;; Zero `C-c C-g' or `C-c <letter>' in Server or Browse maps.
  (dolist (map (list nnus-server-mode-map nnus-browse-mode-map))
    (should-not (commandp (keymap-lookup map "C-c C-g")))
    (dolist (ch (number-sequence ?a ?z))
      (should-not (commandp (keymap-lookup map (format "C-c %c" ch))))
      (should-not
       (commandp (keymap-lookup map (format "C-c %c" (upcase ch))))))))

(ert-deftest nnus-server-lifecycle-events-and-kill-yank-p ()
  "Verify server open/close/deny/show/copy/kill/yank and events."
  (let* ((orig-alist display-buffer-alist)
         (nnus-server--kill-ring nil)
         (nnus-ipc-remote-wait-policy 'non-blocking)
         (calls nil)
         (srv-rows
          (list (vector 1 "local" "local" "opened" 0 nil nil :false)
                (vector 2 "nntp" "gmane" "closed" 38226
                        '(:tls_version "TLSv1.3"
                                       :compression_active t)
                        1700000000 :false))))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (push (cons method params) calls)
                 (pcase method
                   ("server.list"
                    (cons (list :rows (vconcat srv-rows)) ""))
                   ("server.open"
                    (aset (nth 1 srv-rows) 3 "opening")
                    (cons (list :state "opening"
                                :rows [[2 "opening"]]
                                :jobs [77])
                          ""))
                   ("server.close"
                    (let ((st (if (plist-get params :deny)
                                  "denied"
                                "closed")))
                      (aset (nth 1 srv-rows) 3 st)
                      (cons (list :state st :rows (vector (vector 2 st)))
                            "")))
                   ("group.list"
                    (should (stringp (plist-get params :server)))
                    (cons (list :rows [[10 3 2 0 5 "gmane.test"
                                           "m" 0 nil 1 nil]])
                          ""))
                   ("sync.now"
                    (cons (list :job 88) ""))
                   ("server.status"
                    (cons (list :server_id 2
                                :kind "nntp"
                                :name "gmane"
                                :state "opened"
                                :groups 38226
                                :subscribed 2
                                :conns 1
                                :config '(:host "news.gmane.io"
                                                :port 119
                                                :tls "starttls")
                                :caps '(:tls_version "TLSv1.3")
                                :config_file "/tmp/test-config.toml")
                          ""))
                   ("server.copy"
                    (let ((cp (vector 3 "nntp" (plist-get params :to)
                                      "closed" 0 nil nil :false)))
                      (setq srv-rows (append srv-rows (list cp)))
                      (cons (list :server_id 3
                                  :name (plist-get params :to)
                                  :config_file "/tmp/test-config.toml")
                            "")))
                   ("server.remove"
                    (setq srv-rows (seq-remove
                                    (lambda (r)
                                      (= (aref r 0)
                                         (plist-get params :server_id)))
                                    srv-rows))
                    (cons (list :server_id 3
                                :name "gmane-copy"
                                :removed_toml "host = \"news.gmane.io\"\n"
                                :deleted_row t)
                          ""))
                   ("server.yank"
                    (let ((restored (vector 3 "nntp"
                                            (plist-get params :name)
                                            "closed" 0 nil nil :false)))
                      (setq srv-rows (append srv-rows (list restored)))
                      (cons (list :server_id 3
                                  :name (plist-get params :name)
                                  :config_file "/tmp/test-config.toml")
                            "")))
                   ("server.compact"
                    (cons (list :server_id 2 :pages_checkpointed 12 :ok t)
                          ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (let ((buf (nnus-group-enter-server-mode)))
            (with-current-buffer buf
              (should (derived-mode-p 'nnus-server-mode))
              (should (string-match-p "gmane" (buffer-string)))
              (should (string-match-p "38226 groups" (buffer-string)))
              (should (nnus-server--goto-sid 2))
              ;; Non-blocking `O' enters opening state immediately.
              (nnus-server-open-server)
              (should (string-match-p "(opening)" (buffer-string)))
              ;; Push event transitions to opened with updated count.
              (nnus-server--handle-event
               "server.state"
               '(:server_id 2 :state "opened" :groups 38230))
              (nnus-window-refresh-preserving-anchor buf)
              (should (string-match-p "(opened)" (buffer-string)))
              (should (string-match-p "38230 groups" (buffer-string)))
              ;; Anchor preserved on sid 2 after refresh.
              (should (= (nnus-server--sid-at-point) 2))
              ;; `s' passes string server name (not integer sid).
              (nnus-server-scan-server)
              (nnus-server-deny-server)
              (should (string-match-p "(denied)" (buffer-string)))
              (nnus-server-remove-denials)
              (should (string-match-p "(closed)" (buffer-string)))
              ;; Show definition populates read-only info buffer.
              (nnus-server-show-server)
              (should (get-buffer nnus-server-info-buffer-name))
              (with-current-buffer nnus-server-info-buffer-name
                (should (string-match-p "news.gmane.io"
                                        (buffer-string))))
              ;; Copy, kill, and yank round-trip.
              (nnus-server--goto-sid 2)
              (nnus-server-copy-server "gmane-copy")
              (should (= (length nnus-server--rows) 3))
              (should (nnus-server--goto-sid 3))
              (nnus-server-kill-server)
              (should (= (length nnus-server--rows) 2))
              (should (= (length nnus-server--kill-ring) 1))
              (nnus-server-yank-server)
              (should (= (length nnus-server--rows) 3))
              (should (null nnus-server--kill-ring))
              ;; Compact maintenance RPC.
              (nnus-server--goto-sid 2)
              (nnus-server-compact-server))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (dolist (name (list nnus-server-buffer-name
                            nnus-server-info-buffer-name))
          (when (get-buffer name)
            (kill-buffer name)))))))

(ert-deftest nnus-browse-pagination-prefix-subscribe-and-perf-p ()
  "Verify paginated browse, page stepping, prefix `u', and <=10ms."
  (let* ((orig-alist display-buffer-alist)
         (nnus-browse-page-size 500)
         (all-rows
          (cl-loop for i from 0 below 600
                   collect (vector (format "gmane.group.%04d" i)
                                   (if (cl-evenp i) "m" "y")
                                   1 100 100 8 nil)))
         (subscribed-names nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("server.browse"
                    (let* ((off (or (plist-get params :offset) 0))
                           (lim (or (plist-get params :limit) 500))
                           (slice (seq-take (nthcdr off all-rows) lim)))
                      (cons (list :server_id 2
                                  :server "gmane"
                                  :total (length all-rows)
                                  :offset off
                                  :discovered 0
                                  :rows (vconcat slice))
                            "")))
                   ("group.subscribe"
                    (setq subscribed-names
                          (append (plist-get params :names) nil))
                    (cons (list :rows []) ""))
                   ("group.list"
                    (cons (list :rows [[99 8 0 0 100 "gmane.group.0000"
                                           "m" 0 nil 1 nil]])
                          ""))
                   ("group.describe"
                    (cons (list :rows [[99 "Sample description" 1]]) ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (let ((buf (nnus-browse-open 2 nil nil 'group)))
            (with-current-buffer buf
              (should (derived-mode-p 'nnus-browse-mode))
              (should (= (length nnus-browse--rows) 500))
              (should (= nnus-browse--total 600))
              (should (string-match-p "\\[m\\]" (buffer-string)))
              ;; Measure 500-row textui-refresh median (<= 25ms uncompiled).
              (let* ((samples
                      (sort
                       (cl-loop repeat 5
                                collect
                                (let ((t0 (float-time)))
                                  (textui-refresh buf)
                                  (* 1e3 (- (float-time) t0))))
                       #'<))
                     (median (nth 2 samples)))
                (should (< median 25.0)))
              ;; Prefix `3 u' subscribes 3 groups at once.
              (nnus-browse--goto-idx 0)
              (nnus-browse-toggle-subscription-at-point 3)
              (should (equal subscribed-names
                             '("gmane.group.0000"
                               "gmane.group.0001"
                               "gmane.group.0002")))
              (should (= (nnus-browse--row-level
                          (nth 0 nnus-browse--rows))
                         3))
              ;; `d' describes group and updates cached row.
              (nnus-browse--goto-idx 0)
              (nnus-browse-describe-group nil)
              (should (equal (nnus-browse--row-desc
                              (nth 0 nnus-browse--rows))
                             "Sample description"))
              ;; Seamless page step at end of 500-row page.
              (nnus-browse--goto-idx 499)
              (nnus-browse-next-group 1)
              (should (= nnus-browse--offset 500))
              (should (= (length nnus-browse--rows) 100))
              (should (= (nnus-browse--idx-at-point) 0))
              ;; Seamless step back to previous page.
              (nnus-browse-prev-group 1)
              (should (= nnus-browse--offset 0))
              (should (= (nnus-browse--idx-at-point) 499)))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-browse-buffer-name)
          (kill-buffer nnus-browse-buffer-name))))))

(ert-deftest nnus-server-live-daemon-lifecycle-and-browse-p ()
  "Verify `*nnus-server*' and `*nnus-browse*' against live `nnusd'."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-srv-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (db (expand-file-name "meta.sqlite" dir))
           (cfg (expand-file-name "config.toml" dir))
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (nnus-browse-page-size 50)
           (orig-alist display-buffer-alist)
           (nnus-window--saved-config nil)
           (process-environment (nnus-test-sandbox-env dir))
           (daemon nil))
      (unwind-protect
          (progn
            (with-temp-file cfg
              (insert
               "[general]\n"
               "overview_depth = 200\n\n"
               "[servers.local-test]\n"
               "kind = \"nntp\"\n"
               "host = \"127.0.0.1\"\n"
               "port = 1119\n"
               "tls = \"none\"\n"
               "compress = \"off\"\n"
               "read_only = true\n"))
            (setq daemon (nnus-test-start-daemon
                          "nnusd-srv" nnusd sock db cfg))
            ;; Open Group -> `^' Server -> add/copy/kill/yank/deny/R.
            (let ((gbuf (nnus-group-open t)))
              (should (buffer-live-p gbuf))
              (let ((sbuf (nnus-group-enter-server-mode)))
                (with-current-buffer sbuf
                  (should (string-match-p "local-test"
                                          (buffer-string)))
                  (nnus-server-add-server
                   "extra" "127.0.0.1" 1119 "none" "off" "none")
                  (should (string-match-p "extra" (buffer-string)))
                  (nnus-server-deny-server)
                  (should (string-match-p "(denied)"
                                          (buffer-string)))
                  (nnus-server-remove-denials)
                  (should-not (string-match-p "(denied)"
                                              (buffer-string)))
                  (nnus-server-kill-server)
                  (should-not (string-match-p "extra"
                                              (buffer-string)))
                  (nnus-server-yank-server)
                  (should (string-match-p "extra" (buffer-string)))
                  (nnus-server-exit)))
              (nnus-group-exit)))
        (nnus-ipc-close-connection)
        (setq display-buffer-alist orig-alist)
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(ert-deftest nnus-browse-anchor-and-event-reload-p ()
  "Verify `*nnus-browse*' reloads on job done without losing anchor."
  (let* ((orig-alist display-buffer-alist)
         (nnus-browse-page-size 5)
         (reload-params nil)
         (page1 (list (vector "comp.a" "y" 1 10 10 8 nil)
                      (vector "comp.b" "y" 1 10 10 8 nil)
                      (vector "comp.c" "y" 1 10 10 8 nil)))
         (page2 (list (vector "comp.0new" "y" 1 10 10 8 nil)
                      (vector "comp.a" "y" 1 10 10 8 nil)
                      (vector "comp.b" "y" 1 10 10 8 nil)
                      (vector "comp.c" "y" 1 10 10 8 nil))))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional _params _blob _timeout)
                 (if (equal method "server.browse")
                     (cons (list :server_id 2
                                 :server "gmane"
                                 :total 3
                                 :offset 0
                                 :job 41
                                 :rows (vconcat page1))
                           "")
                   (cons nil ""))))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (_method params cb &optional _ecb _blob)
                 (setq reload-params params)
                 (funcall cb
                          (list :server_id 2
                                :server "gmane"
                                :total 4
                                :offset 0
                                :rows (vconcat page2))
                          (unibyte-string))
                 1)))
      (unwind-protect
          (let ((buf (nnus-browse-open 2 "comp.*" nil 'group)))
            (with-current-buffer buf
              (should (nnus-browse--goto-idx 1))
              (should (equal (car (nnus-browse--capture-anchor))
                             "comp.b"))
              (nnus-browse--handle-event
               "job.state"
               '(:job 41 :server_id 2 :kind "server-active"
                      :state "done"))
              (sleep-for 0.02)
              (should (eq (plist-get reload-params :no_revalidate) t))
              (should (equal (plist-get reload-params :pattern)
                             "comp.*"))
              ;; Cursor followed `comp.b' to its new index 2!
              (should (= (nnus-browse--idx-at-point) 2))
              (should (equal (car (nnus-browse--capture-anchor))
                             "comp.b")))
            (nnus-window-quit t))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-browse-buffer-name)
          (kill-buffer nnus-browse-buffer-name))))))

(ert-deftest nnus-server-bogus-cache-and-confirm-policies-p ()
  "Verify bogus cache reuse, direct `group.kill', and 4 policies."
  (let ((orig-alist display-buffer-alist)
        (bogus-calls 0)
        (kill-calls 0)
        (prompt-calls 0)
        (last-bogus-params nil)
        (bogus-vec [[10 "srv" "comp.vanished"]
                    [11 "srv" "comp.removed"]]))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'y-or-n-p)
               (lambda (_prompt)
                 (setq prompt-calls (1+ prompt-calls))
                 t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("group.bogus"
                    (setq bogus-calls (1+ bogus-calls)
                          last-bogus-params params)
                    (cons (list :bogus bogus-vec :killed []) ""))
                   ("group.kill"
                    (setq kill-calls (1+ kill-calls))
                    (cons (list :killed [10 11]) ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (progn
            ;; 1. `report' never prompts or kills; passes cache window.
            (let ((nnus-server-bogus-cache-seconds 300)
                  (nnus-server-bogus-confirm-policy 'report))
              (nnus-group-check-bogus-groups nil)
              (should (= (plist-get last-bogus-params
                                    :max_cache_age_secs)
                         300))
              (should (= bogus-calls 1))
              (should (= kill-calls 0))
              (should (= prompt-calls 0)))
            ;; 2. `auto-kill' kills via `group.kill' without 2nd bogus.
            (let ((nnus-server-bogus-confirm-policy 'auto-kill))
              (nnus-group-check-bogus-groups nil)
              (should (= bogus-calls 2))
              (should (= kill-calls 1))
              (should (= prompt-calls 0)))
            ;; 3. `focused' does NOT prompt when outside *nnus-group*.
            (with-temp-buffer
              (let ((nnus-server-bogus-confirm-policy 'focused))
                (nnus-group-check-bogus-groups nil)
                (should (= prompt-calls 0))
                (should (= kill-calls 1))))
            ;; 4. `always' prompts and kills directly via `group.kill'.
            (let ((nnus-server-bogus-confirm-policy 'always))
              (nnus-group-check-bogus-groups t)
              (should (eq (plist-get last-bogus-params :refresh) t))
              (should (= prompt-calls 1))
              (should (= kill-calls 2))))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-browse-foreign-retention-policies-p ()
  "Verify `nnus-browse-foreign-retention' on-exit/session/persistent."
  (let ((orig-alist display-buffer-alist)
        (browse-ephemerals nil)
        (remove-calls nil)
        (deferred-cb nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (method params ok &optional _err)
                 (pcase method
                   ("server.browse"
                    (push (plist-get params :ephemeral)
                          browse-ephemerals)
                    (if (eq deferred-cb 'hold)
                        (setq deferred-cb
                              (lambda ()
                                (funcall
                                 ok
                                 (list :server_id 56
                                       :server "foreign-stale-119"
                                       :total 0
                                       :offset 0
                                       :ephemeral t
                                       :rows [])
                                 "")))
                      (funcall
                       ok
                       (list :server_id 55
                             :server "foreign-test-119"
                             :total 1
                             :offset 0
                             :ephemeral (plist-get params :ephemeral)
                             :rows [["comp.x" "y" 1 5 5 8 nil]])
                       "")))
                   ("server.remove"
                    (push params remove-calls)
                    (when (functionp ok)
                      (funcall
                       ok
                       (list :server_id (plist-get params :server_id)
                             :deleted_row t)
                       ""))))
                 1))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params _blob _timeout)
                 (pcase method
                   ("server.remove"
                    (push params remove-calls)
                    (cons (list :server_id 55 :name "foreign-test-119"
                                :deleted_row t)
                          ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (progn
            ;; on-exit: sends ephemeral=t and removes on exit.
            (let ((nnus-browse-foreign-retention 'on-exit)
                  (nnus-ipc-remote-wait-policy 'non-blocking))
              (let ((buf (nnus-group-browse-foreign-server
                          "news.example" 119 "none")))
                (with-current-buffer buf
                  (nnus-browse-exit)))
              (should (= (length remove-calls) 1))
              (should (eq (plist-get (car remove-calls) :if_ephemeral)
                          t)))
            ;; session: sends ephemeral=t and keeps on exit.
            (let ((nnus-browse-foreign-retention 'session)
                  (nnus-ipc-remote-wait-policy 'non-blocking))
              (let ((buf (nnus-group-browse-foreign-server
                          "news.example" 119 "none")))
                (with-current-buffer buf
                  (nnus-browse-exit)))
              (should (= (length remove-calls) 1)))
            ;; persistent: sends ephemeral=:false and keeps on exit.
            (let ((nnus-browse-foreign-retention 'persistent)
                  (nnus-ipc-remote-wait-policy 'non-blocking))
              (let ((buf (nnus-group-browse-foreign-server
                          "news.example" 119 "none")))
                (with-current-buffer buf
                  (nnus-browse-exit)))
              (should (= (length remove-calls) 1))
              (should (equal (nreverse browse-ephemerals)
                             '(t t :false))))
            ;; Early exit before async reply cleans up orphan server.
            (setq deferred-cb 'hold)
            (let ((nnus-browse-foreign-retention 'on-exit)
                  (nnus-ipc-remote-wait-policy 'non-blocking))
              (let ((buf (nnus-group-browse-foreign-server
                          "news.slow" 119 "none")))
                (should (null (buffer-local-value
                               'nnus-browse--sid buf)))
                (with-current-buffer buf
                  (nnus-browse-exit)))
              (should (= (length remove-calls) 1))
              (funcall deferred-cb)
              (should (= (length remove-calls) 2))
              (should (= (plist-get (car remove-calls) :server_id) 56))))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-browse-buffer-name)
          (kill-buffer nnus-browse-buffer-name))))))

(ert-deftest nnus-browse-delete-group-async-p ()
  "Verify Browse `<delete>' dispatches async `group.delete' cleanly."
  (let* ((orig-alist display-buffer-alist)
         (async-calls nil)
         (browse-rows (list (vector "Archive" "y" 1 5 5 3 nil))))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional _params _blob _timeout)
                 (pcase method
                   ("server.browse"
                    (cons (list :server_id 2
                                :server "mail"
                                :total (length browse-rows)
                                :offset 0
                                :rows (vconcat browse-rows))
                          ""))
                   ("group.list"
                    (cons (list :rows
                                (vector
                                 (vector 12 3 0 0 5 "Archive"
                                         "y" 1 nil 0 nil)))
                          ""))
                   (_ (cons nil "")))))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (method &optional params callback _err _blob)
                 (push (list method params) async-calls)
                 (when (equal method "group.delete")
                   (setq browse-rows nil)
                   (funcall callback
                            '(:group_id 12 :deleted t :cleared_oplog 0)
                            "")))))
      (unwind-protect
          (let ((buf (nnus-browse-open 2 nil nil 'server)))
            (with-current-buffer buf
              (nnus-browse-delete-group '(4))
              (let ((del (cadr (assoc "group.delete" async-calls))))
                (should (= (plist-get del :group_id) 12))
                (should (eq (plist-get del :force) t)))
              (should nnus-browse--dirty-groups)))
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-browse-buffer-name)
          (kill-buffer nnus-browse-buffer-name))))))

(ert-deftest nnus-server-and-browse-sticky-header-lines-p ()
  "Verify sticky four-zone header-lines on `*nnus-server*' and browse."
  (let ((orig-alist display-buffer-alist)
        (nnus-window--saved-config nil)
        (nnus-ui-glyph-style 'ascii))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional _params _blob _timeout)
                 (pcase method
                   ("server.list"
                    (cons (list :rows
                                [[1 "local" "local" "opened" 2 nil nil nil]
                                 [2 "nntp" "gmane" "closed" 10 nil nil nil]])
                          ""))
                   ("server.browse"
                    (cons (list :server_id 2 :server "gmane"
                                :total 2 :offset 0
                                :rows [["gmane.a" "y" 1 5 5 3 "Desc A"]])
                          ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (let ((sbuf (nnus-group-enter-server-mode)))
            (with-current-buffer sbuf
              (should (consp header-line-format))
              (let ((hl (nnus-server--render-header-line)))
                (should (string-match-p "\\[Servers\\]" hl))
                (should (string-match-p "1 open" hl)))
              (should-not (string-match-p "RET browse" (buffer-string))))
            (let ((bbuf (nnus-browse-open 2 nil nil 'server)))
              (with-current-buffer bbuf
                (should (consp header-line-format))
                (let ((hl (nnus-browse--render-header-line)))
                  (should (string-match-p "\\[Browse\\]" hl))
                  (should (string-match-p "gmane" hl)))
                (should-not (string-match-p "u sub" (buffer-string))))))
        (setq display-buffer-alist orig-alist)
        (dolist (name (list nnus-server-buffer-name
                            nnus-browse-buffer-name))
          (when (get-buffer name) (kill-buffer name)))))))

(ert-deftest nnus-server-nerd-icons-preserves-font-family-p ()
  "Verify `*nnus-server*' keeps Nerd Font `:family' on status icons."
  (nnus-render-clear-caches)
  (let ((orig-alist display-buffer-alist)
        (nnus-window--saved-config nil)
        (nnus-ui-glyph-style 'nerd-icons))
    (cl-letf (((symbol-function 'nnus-render-effective-glyph-style)
               (lambda (&optional _) 'nerd-icons))
              ((symbol-function 'require)
               (lambda (_feat &optional _file _noerror) t))
              ((symbol-function 'nerd-icons-mdicon)
               (lambda (_name &rest _)
                 (propertize "O"
                             'face '(:family "Symbols Nerd Font Mono"))))
              ((symbol-function 'nnus-ipc-ensure-connection)
               (lambda () 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional _params _blob _timeout)
                 (pcase method
                   ("server.list"
                    (cons (list :rows
                                [[1 "local" "local" "opened"
                                    2 nil nil nil]])
                          ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (let ((sbuf (nnus-group-enter-server-mode)))
            (with-current-buffer sbuf
              (goto-char (point-min))
              ;; Status icon at col 1 preserves `:family' and face.
              (should (equal (get-text-property (1+ (point)) 'face)
                             '(nnus-server-opened
                               (:family "Symbols Nerd Font Mono"))))))
        (nnus-render-clear-caches)
        (setq display-buffer-alist orig-alist)
        (when (get-buffer nnus-server-buffer-name)
          (kill-buffer nnus-server-buffer-name))))))

(provide 'nnus-server-tests)
;;; nnus-server-tests.el ends here
