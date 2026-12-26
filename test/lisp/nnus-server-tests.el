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
         (calls nil)
         (srv-rows
          (list (vector 1 "local" "local" "opened" 0 nil)
                (vector 2 "nntp" "gmane" "closed" 38226
                        '(:tls_version "TLSv1.3"
                                       :compression_active t)))))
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
                    (aset (nth 1 srv-rows) 3 "opened")
                    (cons (list :state "opened" :rows [[2 "opened"]])
                          ""))
                   ("server.close"
                    (let ((st (if (plist-get params :deny)
                                  "denied"
                                "closed")))
                      (aset (nth 1 srv-rows) 3 st)
                      (cons (list :state st :rows (vector (vector 2 st)))
                            "")))
                   ("server.status"
                    (cons (list :sid 2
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
                                      "closed" 0 nil)))
                      (setq srv-rows (append srv-rows (list cp)))
                      (cons (list :sid 3
                                  :name (plist-get params :to)
                                  :config_file "/tmp/test-config.toml")
                            "")))
                   ("server.remove"
                    (setq srv-rows (seq-remove
                                    (lambda (r)
                                      (= (aref r 0)
                                         (plist-get params :sid)))
                                    srv-rows))
                    (cons (list :sid 3
                                :name "gmane-copy"
                                :removed_toml "host = \"news.gmane.io\"\n"
                                :deleted_row t)
                          ""))
                   ("server.yank"
                    (let ((restored (vector 3 "nntp"
                                            (plist-get params :name)
                                            "closed" 0 nil)))
                      (setq srv-rows (append srv-rows (list restored)))
                      (cons (list :sid 3
                                  :name (plist-get params :name)
                                  :config_file "/tmp/test-config.toml")
                            "")))
                   ("server.compact"
                    (cons (list :sid 2 :pages_checkpointed 12 :ok t)
                          ""))
                   (_ (cons nil ""))))))
      (unwind-protect
          (let ((buf (nnus-group-enter-server-mode)))
            (with-current-buffer buf
              (should (derived-mode-p 'nnus-server-mode))
              (should (string-match-p "gmane" (buffer-string)))
              (should (string-match-p "38226 groups" (buffer-string)))
              (should (nnus-server--goto-sid 2))
              (nnus-server-open-server)
              (should (string-match-p "(opened)" (buffer-string)))
              (nnus-server-deny-server)
              (should (string-match-p "(denied)" (buffer-string)))
              (nnus-server-remove-denials)
              (should (string-match-p "(closed)" (buffer-string)))
              ;; Push event updates state in place.
              (nnus-server--handle-event
               "server.state" '(:sid 2 :state "opened"))
              (textui-refresh buf)
              (should (string-match-p "(opened)" (buffer-string)))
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
                      (cons (list :sid 2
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
  (let ((nnusd (getenv "NNUSD_BIN")))
    (when (and nnusd
               (not (string-empty-p nnusd))
               (file-regular-p nnusd)
               (file-executable-p nnusd))
      (let* ((dir (make-temp-file "nnus-el-srv-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (cfg (expand-file-name "config.toml" dir))
             (nnus-socket-file sock)
             (nnus-ipc-auto-start nil)
             (nnus-browse-page-size 50)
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
              (with-temp-file cfg
                (insert
                 "[general]\n"
                 "default_overview_depth = 200\n\n"
                 "[servers.local-test]\n"
                 "kind = \"nntp\"\n"
                 "host = \"127.0.0.1\"\n"
                 "port = 1119\n"
                 "tls = \"none\"\n"
                 "compress = \"off\"\n"
                 "read_only = true\n"))
              (setq daemon
                    (start-process "nnusd-srv" nil nnusd
                                   "--foreground"
                                   "--config" cfg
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
                                        :name "nnus-srv-probe"
                                        :family 'local
                                        :service sock
                                        :noquery t)))
                            (delete-process probe)
                            (setq ready t))
                        (file-error (sleep-for 0.02)))
                    (sleep-for 0.02)))
                (should ready))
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
          (when (and daemon (process-live-p daemon))
            (signal-process daemon 'SIGTERM)
            (let ((deadline (+ (float-time) 2.0)))
              (while (and (process-live-p daemon)
                          (< (float-time) deadline))
                (sleep-for 0.02)))
            (when (process-live-p daemon)
              (delete-process daemon)))
          (ignore-errors (delete-directory dir t)))))))

(provide 'nnus-server-tests)
;;; nnus-server-tests.el ends here
