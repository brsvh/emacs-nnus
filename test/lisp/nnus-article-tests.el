;;; nnus-article-tests.el --- Article view and delegation ERT suite -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-article.el' and Summary article selection:
;; keymap audit across all 105 Summary/Article/URL bindings, full
;; 27-assertion Article->Summary key delegation, `nnus-wrap-text'
;; zero-overwidth wrapping, raw diff rendering, quote folding, URL
;; collection/copy, cold async fetch with stale-reply discard,
;; cross-article search, and live `nnusd' end-to-end verification.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-article)
(require 'nnus-summary)

(ert-deftest nnus-article-keymap-audit-p ()
  "Verify all 105 Summary, Article, and URL button bindings."
  ;; Summary article selection & reading bindings (67).
  (dolist (key '("TAB" "RET" "M-t" "M-R" "M-S" "M-r" "M-s M-r"
                 "M-s M-s" "C-M-p" "C-M-n" "M-RET" "SPC" "," "."
                 "<" ">" "A w" "A <backtab>" "A TAB" "A s" "A g"
                 "A e" "A b" "A >" "A <" "A M-RET" "A RET" "A p"
                 "A <delete>" "A DEL" "A S-SPC" "A n" "A SPC"
                 "G o" "G l" "G j" "G U" "G u" "G b" "G f"
                 "G C-p" "G C-n" "G P" "G N" "G p" "G n"
                 "M k" "N" "P" "W t" "[" "]" "g" "h" "j" "k" "l"
                 "n" "p" "s" "t" "w" "DEL" "<backtab>" "<mouse-2>"
                 "S-SPC" "<delete>"))
    (should (commandp (keymap-lookup nnus-summary-mode-map key))))
  ;; Article mode own + delegated bindings (35).
  (dolist (key '("C-d" "e" "C-h b" "C-h c" "C-h k" ">" "<" "?"
                 "s" "h" "C-c C-b" "C-c TAB" "S-SPC" "SPC"
                 "M-g" "M-^" "M-#" "M-*" "M-u" "DEL" "<delete>"
                 "0" "1" "2" "3" "4" "5" "6" "7" "8" "9" "-"
                 "<remap> <self-insert-command>" "<backtab>" "TAB"))
    (should (commandp (keymap-lookup nnus-article-mode-map key))))
  ;; URL button map bindings (3).
  (dolist (key '("<mouse-2>" "RET" "u"))
    (should (commandp (keymap-lookup nnus-article-url-button-map key))))
  ;; Forbidden `C-c C-g' and `C-c <letter>' on Article mode map.
  (should-not
   (commandp (keymap-lookup nnus-article-mode-map "C-c C-g")))
  (dolist (ch (number-sequence ?a ?z))
    (should-not
     (commandp (keymap-lookup nnus-article-mode-map
                              (format "C-c %c" ch))))
    (should-not
     (commandp (keymap-lookup nnus-article-mode-map
                              (format "C-c %c" (upcase ch)))))))

(defun nnus-article-tests--type (buf key-str &optional prefix)
  "Simulate typing KEY-STR in BUF with optional PREFIX argument."
  (with-current-buffer buf
    (setq unread-command-events
          (listify-key-sequence (key-parse key-str)))
    (let* ((k (read-key-sequence-vector nil t))
           (cmd (keymap-lookup nil (key-description k) t)))
      (setq last-command-event (aref k (1- (length k)))
            this-command cmd)
      (let ((current-prefix-arg prefix))
        (call-interactively cmd))
      (setq unread-command-events nil))))

(ert-deftest nnus-article-summary-delegation-p ()
  "Verify all 27 Article->Summary key delegation assertions."
  (let ((sum (generate-new-buffer "*nnus-test-sum*"))
        (art (generate-new-buffer "*nnus-test-art*"))
        (log nil))
    (unwind-protect
        (cl-letf*
            ((rec (lambda (tag)
                    (lambda (&optional arg)
                      (interactive "P")
                      (push (list tag (buffer-name)
                                  (buffer-name
                                   (window-buffer (selected-window)))
                                  arg)
                            log))))
             ((symbol-function 'nnus-summary-mark-as-read-forward)
              (funcall rec "d"))
             ((symbol-function 'nnus-summary-tick-article-forward)
              (funcall rec "tick"))
             ((symbol-function 'nnus-summary-next-unread-article)
              (funcall rec "n"))
             ((symbol-function 'nnus-summary-show-article)
              (funcall rec "g"))
             ((symbol-function 'nnus-summary-exit)
              (funcall rec "q"))
             ((symbol-function 'nnus-summary-clear-mark-forward)
              (funcall rec "M-u"))
             ((symbol-function 'nnus-summary-unmark-as-processable)
              (funcall rec "M-#"))
             ((symbol-function 'nnus-summary-next-same-subject)
              (funcall rec "C-M-n"))
             ((symbol-function 'nnus-summary-toggle-header)
              (funcall rec "W-t"))
             ((symbol-function 'nnus-summary-unmark-all-processable)
              (funcall rec "M-P-U"))
             ((symbol-function 'nnus-summary-catchup-and-exit)
              (funcall rec "Z-c"))
             ((symbol-function 'nnus-summary-mark-thread)
              (funcall rec "T-#"))
             ((symbol-function 'nnus-summary-pop-article)
              (funcall rec "G-o"))
             ((symbol-function 'nnus-summary-browse-url)
              (funcall rec "A-w"))
             ((symbol-function 'nnus-summary-search-article-forward)
              (funcall rec "M-s-M-s"))
             ((symbol-function 'nnus-article-goto-next-page)
              (funcall rec "art-SPC"))
             ((symbol-function 'nnus-article-goto-prev-page)
              (funcall rec "art-DEL"))
             ((symbol-function 'nnus-article-show-summary)
              (funcall rec "art-h")))
          (with-current-buffer sum
            (nnus-summary-mode))
          (with-current-buffer art
            (nnus-article-mode)
            (setq nnus-article--summary sum))
          (delete-other-windows)
          (set-window-buffer (selected-window) sum)
          (select-window (split-window-below))
          (set-window-buffer (selected-window) art)
          (cl-flet ((expect (keys prefix want-tag want-buf)
                      (setq log nil)
                      (nnus-article-tests--type art keys prefix)
                      (let ((hit (car log)))
                        (should hit)
                        (should (equal (nth 0 hit) want-tag))
                        (should (equal (nth 1 hit) want-buf))
                        (should (equal (nth 3 hit) prefix)))))
            ;; 1-8: Single, special-mode shadowed, Meta, Control keys.
            (expect "d" nil "d" (buffer-name sum))
            (expect "!" 3 "tick" (buffer-name sum))
            (expect "n" nil "n" (buffer-name sum))
            (expect "g" nil "g" (buffer-name sum))
            (expect "q" nil "q" (buffer-name sum))
            (expect "M-u" '(4) "M-u" (buffer-name sum))
            (expect "M-#" nil "M-#" (buffer-name sum))
            (expect "C-M-n" nil "C-M-n" (buffer-name sum))
            ;; 9-15: Multi-key prefix sequences with prefix args.
            (expect "W t" nil "W-t" (buffer-name sum))
            (expect "M P U" '(4) "M-P-U" (buffer-name sum))
            (expect "Z c" nil "Z-c" (buffer-name sum))
            (expect "T #" nil "T-#" (buffer-name sum))
            (expect "G o" 7 "G-o" (buffer-name sum))
            (expect "A w" '(4) "A-w" (buffer-name sum))
            (expect "M-s M-s" nil "M-s-M-s" (buffer-name sum))
            ;; 16-18: Article own keys stay local.
            (expect "SPC" nil "art-SPC" (buffer-name art))
            (expect "DEL" nil "art-DEL" (buffer-name art))
            (expect "h" nil "art-h" (buffer-name art))
            ;; 19-27: Static keymap & window focus invariants.
            (should (eq (keymap-lookup nnus-article-mode-map "TAB")
                        #'forward-button))
            (should (eq (keymap-lookup nnus-article-mode-map "RET")
                        #'push-button))
            (should (eq (keymap-lookup nnus-article-mode-map "3")
                        #'digit-argument))
            (should (eq (keymap-lookup nnus-article-mode-map "-")
                        #'negative-argument))
            (with-current-buffer art
              (should (eq (keymap-lookup nil "C-u")
                          #'universal-argument))
              (should (eq (keymap-lookup nil "M-x")
                          #'execute-extended-command))
              ;; `C-h c` resolves delegated single & prefix keys.
              (should (equal (nth 2 (nnus-article--resolve-key-help
                                     (key-parse "d")))
                             #'nnus-summary-mark-as-read-forward)))
            (should-not (eq (keymap-lookup nnus-article-mode-map "C-c")
                            #'nnus-article-read-summary-keys))
            (setq log nil)
            (nnus-article-tests--type art "d")
            (should (equal (nth 2 (car log)) (buffer-name sum)))
            (should (eq (window-buffer (selected-window)) art))))
      (when (buffer-live-p art) (kill-buffer art))
      (when (buffer-live-p sum) (kill-buffer sum)))))

(ert-deftest nnus-article-wrap-diff-fold-and-urls-p ()
  "Verify prose wrapping, raw diffs, quote fold, and URL buttons."
  ;; 1. `nnus-wrap-text' wraps ASCII, CJK, and quote prefixes <= 40.
  (let* ((prose (concat "This is a long English paragraph with\t"
                        "tabs and 中文连续字符测试字符串测试测试 "
                        "https://example.org/very/long/path/segment"))
         (wrapped (nnus-wrap-text prose 40))
         (qtext (concat "> > Quoted line that easily exceeds "
                        "forty display columns in total width"))
         (qwrapped (nnus-wrap-text qtext 40 'quote)))
    (dolist (line (split-string wrapped "\n"))
      (should (<= (string-width line) 40)))
    (dolist (line (split-string qwrapped "\n"))
      (should (<= (string-width line) 40))
      (should (string-prefix-p "> > " line))))
  ;; 2. Full `*nnus-article*' render with diff, folded quote, and URL.
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (sum (generate-new-buffer "*nnus-art-sum*"))
         (long-diff (concat "diff --git a/x.c b/x.c\n"
                            "--- a/x.c\n+++ b/x.c\n"
                            "@@ -1,2 +1,2 @@\n"
                            "-" (make-string 120 ?a) "\n"
                            "+" (make-string 120 ?b) "\n"))
         (body-txt (concat "Visit https://example.org/docs. and "
                           "mailto:dev@example.org for details.\n"))
         (quote-txt "> q1\n> q2\n> q3\n> q4\n> q5\n")
         (b1 (encode-coding-string body-txt 'utf-8-unix))
         (b2 (encode-coding-string quote-txt 'utf-8-unix))
         (b3 (encode-coding-string long-diff 'utf-8-unix))
         (blob (concat b1 b2 b3))
         (o1 0)
         (l1 (string-bytes b1))
         (o2 l1)
         (l2 (string-bytes b2))
         (o3 (+ l1 l2))
         (l3 (string-bytes b3)))
    (unwind-protect
        (cl-letf (((symbol-function 'nnus-ipc-call)
                   (lambda (method _params &rest _)
                     (should (equal method "article.get"))
                     (cons
                      (list :aid 77
                            :state 2
                            :mime_class 4
                            :headers [["From" "Alice <a@ex>"]
                                      ["Subject" "Patch + URL"]]
                            :parts
                            (vector
                             (list :id 1 :kind "text" :mime "text/plain"
                                   :fold :false :bytes l1 :lines 1
                                   :blob (vector o1 l1))
                             (list :id 2 :kind "quote" :mime "text/plain"
                                   :depth 1 :fold t :bytes l2 :lines 5
                                   :blob (vector o2 l2))
                             (list :id 3 :kind "diff"
                                   :mime "text/x-diff"
                                   :fold :false :bytes l3 :lines 6
                                   :blob (vector o3 l3)))
                            :thread '(:parent nil :root 77 :depth 0))
                      blob))))
          (nnus-article-display sum 77 :sync t :select nil)
          (let ((abuf (get-buffer nnus-article-buffer-name)))
            (should (buffer-live-p abuf))
            (with-current-buffer abuf
              ;; Undo stays disabled after `textui-refresh'.
              (should (eq buffer-undo-list t))
              (should truncate-lines)
              ;; Diff line stays verbatim (> 120 chars unwrapped).
              (goto-char (point-min))
              (should (search-forward (concat "+" (make-string 120 ?b))
                                      nil t))
              (should (eq (get-text-property (line-beginning-position)
                                             'face)
                          'diff-added))
              ;; Quote starts folded; pressing its button expands it.
              (goto-char (point-min))
              (should (search-forward "[+5 quoted lines" nil t))
              (push-button (match-beginning 0))
              (goto-char (point-min))
              (should (search-forward "> q5" nil t))
              ;; URLs collected and `u' copies URL to kill-ring.
              (let ((urls (nnus-article-collect-urls)))
                (should (member "https://example.org/docs" urls))
                (should (member "mailto:dev@example.org" urls)))
              (goto-char (point-min))
              (should (search-forward "https://example.org/docs" nil t))
              (goto-char (match-beginning 0))
              (let ((kill-ring nil))
                (nnus-article-copy-string)
                (should (equal (car kill-ring)
                               "https://example.org/docs"))))))
      (nnus-article-close)
      (when (buffer-live-p sum) (kill-buffer sum))
      (setq display-buffer-alist orig-alist))))

(ert-deftest nnus-article-offline-navigation-async-and-search-p ()
  "Verify `SPC' auto-next, history, cold async discard, and search."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-remote-wait-policy 'non-blocking)
         (nnus-auto-select-next t)
         (nnus-paging-select-next t)
         (nnus-summary-stop-at-end-of-message nil)
         (rows (vector
                (vector 101 0 0
                        (logior nnus-summary--mflag-unread
                                nnus-summary--mflag-unseen
                                nnus-summary--mflag-fetched)
                        1735000001 4 "Alice <a@ex>" "First" 0)
                (vector 102 0 0
                        (logior nnus-summary--mflag-unread
                                nnus-summary--mflag-unseen
                                nnus-summary--mflag-fetched)
                        1735000002 4 "Bob <b@ex>" "Second needle" 0)
                (vector 103 0 0
                        (logior nnus-summary--mflag-unread
                                nnus-summary--mflag-unseen)
                        1735000003 4 "Carol <c@ex>" "Cold remote" 0)))
         (async-cbs nil)
         (get-calls nil)
         (sbuf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (_method params cb _err-cb &rest _)
                 (push (cons (plist-get params :aid) cb) async-cbs)
                 1))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params &rest _)
                 (pcase method
                   ("view.open"
                    (cons (list :view 9 :snap 1 :gid 1 :group "g.art"
                                :server "s" :total 3 :unread 3
                                :unseen 3 :ephemeral :false)
                          ""))
                   ("view.window"
                    (cons (list :snap 1 :anchor 101 :index 0
                                :start_index 0 :total 3
                                :fallback :false :rows rows
                                :guides ["" "" ""])
                          ""))
                   ("view.close"
                    (cons (list :closed t :seen_merged 3) ""))
                   ("article.get"
                    (push params get-calls)
                    (let* ((aid (plist-get params :aid))
                           (hdrs (if (equal (plist-get params :headers)
                                            "all")
                                     (vector
                                      ["From" "Alice <a@ex>"]
                                      (vector
                                       "Message-ID"
                                       (format "<a%d@ex>" aid)))
                                   [["From" "Alice <a@ex>"]]))
                           (txt (format "Body %d %s\n"
                                        aid
                                        (if (= aid 102)
                                            "MAGIC-TOKEN"
                                          "plain")))
                           (b (encode-coding-string txt 'utf-8-unix))
                           (blen (string-bytes b)))
                      (cons
                       (list :aid aid :state 2 :mime_class 0
                             :headers hdrs
                             :parts (vector
                                     (list :id 1 :kind "text"
                                           :mime "text/plain"
                                           :fold :false :bytes blen
                                           :lines 1
                                           :blob (vector 0 blen)))
                             :unread (if (= aid 101) 2 1)
                             :mflags nnus-summary--mflag-fetched
                             :thread '(:parent nil :root 101 :depth 0))
                       b)))
                   (_ (cons nil ""))))))
      (unwind-protect
          (progn
            (setq sbuf (nnus-summary-open :group 1 :all t :sync t))
            (with-current-buffer sbuf
              ;; 1st `SPC` selects row 0 (aid 101).
              (nnus-summary-next-page)
              (should (= nnus-summary--current-article 101))
              (should (= nnus-summary--unread 2))
              ;; 2nd `SPC` at end of short body advances to unread 102.
              (nnus-summary-next-page)
              (should (= nnus-summary--current-article 102))
              ;; `l` returns to 101; `G o` pops back cleanly.
              (nnus-summary-goto-last-article)
              (should (= nnus-summary--current-article 101))
              (nnus-summary-pop-article 1)
              (should (= nnus-summary--current-article 102))
              ;; `t` toggles full headers (`Message-ID` appears).
              (nnus-summary-toggle-header)
              (with-current-buffer (get-buffer nnus-article-buffer-name)
                (goto-char (point-min))
                (should (search-forward "Message-ID:" nil t)))
              ;; `M-s M-s` from row 0 locates MAGIC-TOKEN in aid 102.
              (nnus-summary-beginning-of-buffer)
              (let ((nnus-remote-wait-policy 'wait-explicit))
                (nnus-summary-search-article-forward "MAGIC-TOKEN"))
              (should (= nnus-summary--current-article 102))
              ;; Cold article 103 uses non-blocking async; switching
              ;; back to 101 discards stale 103 callback render.
              (nnus-summary-next-line 1)
              (nnus-summary-select-article)
              (should (= (length async-cbs) 1))
              (with-current-buffer (get-buffer nnus-article-buffer-name)
                (goto-char (point-min))
                (should (search-forward "Fetching article 103" nil t)))
              (nnus-summary-beginning-of-buffer)
              (nnus-summary-select-article)
              (should (= nnus-summary--current-article 101))
              ;; Deliver stale async reply for 103: must NOT overwrite
              ;; displayed aid 101!
              (let ((cb (cdr (car async-cbs)))
                    (b (encode-coding-string "Late 103\n" 'utf-8-unix)))
                (funcall cb
                         (list :aid 103 :state 2 :mime_class 0
                               :headers [["From" "Carol"]]
                               :parts (vector
                                       (list :id 1 :kind "text"
                                             :mime "text/plain"
                                             :fold :false
                                             :bytes (string-bytes b)
                                             :lines 1
                                             :blob
                                             (vector
                                              0 (string-bytes b))))
                               :fetched_remote t)
                         b))
              (with-current-buffer (get-buffer nnus-article-buffer-name)
                (should (= nnus-article--aid 101)))
              ;; `q` closes both `*nnus-summary*' and `*nnus-article*'.
              (nnus-summary-exit-no-update)
              (should-not (get-buffer nnus-article-buffer-name))))
        (nnus-article-close)
        (when (buffer-live-p sbuf) (kill-buffer sbuf))
        (setq display-buffer-alist orig-alist)))))

(ert-deftest nnus-article-live-daemon-select-cruise-and-protected-p ()
  "End-to-end live `nnusd' + loopback NNTP fetch, select, and cruise."
  (let* ((nnusd (getenv "NNUSD_BIN"))
         (nnusctl (or (getenv "NNUSCTL_BIN")
                      (and nnusd
                           (expand-file-name
                            "nnusctl"
                            (file-name-directory nnusd))))))
    (if (not (and nnusd (file-executable-p nnusd)
                  nnusctl (file-executable-p nnusctl)))
        (ert-skip "Set NNUSD_BIN to run live Article test")
      (let* ((dir (make-temp-file "nnus-art-live-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-socket-file sock)
             (nnus-large-newsgroup nil)
             (nnus-remote-wait-policy 'wait-explicit)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment
              (cons (format "XDG_CONFIG_HOME=%s" dir)
                    (cons (format "XDG_STATE_HOME=%s" dir)
                          (cons (format "XDG_DATA_HOME=%s" dir)
                                (cons (format "XDG_CACHE_HOME=%s" dir)
                                      (cl-remove-if
                                       (lambda (s)
                                         (string-prefix-p
                                          "XDG_RUNTIME_DIR=" s))
                                       process-environment))))))
             (articles
              (list
               (cons "<live-1@ex>"
                     (concat
                      "From: Alice <a@ex>\r\n"
                      "Newsgroups: comp.live\r\n"
                      "Subject: Live one\r\n"
                      "Date: Sun, 27 Dec 2026 10:00:00 +0000\r\n"
                      "Message-ID: <live-1@ex>\r\n"
                      "X-Extra-Test: visible-on-all\r\n"
                      "Content-Type: text/plain; charset=utf-8\r\n\r\n"
                      "Hello from https://example.org/one\r\n"))
               (cons "<live-2@ex>"
                     (concat
                      "From: Bob <b@ex>\r\n"
                      "Newsgroups: comp.live\r\n"
                      "Subject: Live ticked\r\n"
                      "Date: Sun, 27 Dec 2026 10:01:00 +0000\r\n"
                      "Message-ID: <live-2@ex>\r\n"
                      "Content-Type: text/plain; charset=utf-8\r\n\r\n"
                      "Ticked body stays ticked.\r\n"))
               (cons "<live-3@ex>"
                     (concat
                      "From: Carol <c@ex>\r\n"
                      "Newsgroups: comp.live\r\n"
                      "Subject: Live three\r\n"
                      "Date: Sun, 27 Dec 2026 10:02:00 +0000\r\n"
                      "Message-ID: <live-3@ex>\r\n"
                      "Content-Type: text/plain; charset=utf-8\r\n\r\n"
                      "Third cached article.\r\n"))))
             (mock-srv nil)
             (mock-port nil)
             (daemon nil))
        (unwind-protect
            (progn
              ;; Minimal loopback read-only NNTP server for `ARTICLE'.
              (setq mock-srv
                    (make-network-process
                     :name "nnus-mock-nntp"
                     :server t
                     :host "127.0.0.1"
                     :service 0
                     :family 'ipv4
                     :coding 'raw-text
                     :noquery t
                     :log (lambda (_s client _msg)
                            (process-send-string
                             client "201 mock read-only ready\r\n"))
                     :filter
                     (lambda (proc chunk)
                       (dolist (line (split-string chunk "\r?\n" t))
                         (cond
                          ((string-match-p "\\`CAPABILITIES\\b" line)
                           (process-send-string
                            proc
                            "101 Caps:\r\nVERSION 2\r\nREADER\r\n.\r\n"))
                          ((string-match-p "\\`MODE READER\\b" line)
                           (process-send-string
                            proc "201 read-only\r\n"))
                          ((string-match "\\`ARTICLE \\(<[^>]+>\\)"
                                         line)
                           (let* ((mid (match-string 1 line))
                                  (raw (cdr (assoc mid articles))))
                             (if raw
                                 (process-send-string
                                  proc
                                  (concat "220 0 " mid "\r\n"
                                          raw ".\r\n"))
                               (process-send-string
                                proc "430 not found\r\n"))))
                          ((string-match-p "\\`QUIT\\b" line)
                           (process-send-string proc "205 bye\r\n")
                           (delete-process proc))
                          (t
                           (process-send-string
                            proc "500 unsupported\r\n")))))))
              (setq mock-port (process-contact mock-srv :service))
              (let ((cfg-dir (expand-file-name "nnus" dir)))
                (make-directory cfg-dir t)
                (with-temp-file (expand-file-name "config.toml" cfg-dir)
                  (insert
                   (format
                    (concat "[servers.mock]\n"
                            "kind = \"nntp\"\n"
                            "host = \"127.0.0.1\"\n"
                            "port = %d\n"
                            "tls = \"none\"\n"
                            "compress = \"off\"\n")
                    mock-port))))
              (with-temp-file tsv
                (insert
                 (concat
                  "comp.live\t1\tLive one\tAlice <a@ex>\t"
                  "Sun, 27 Dec 2026 10:00:00 +0000\t<live-1@ex>\t\t"
                  "220\t2\tXref: mock comp.live:1\n"
                  "comp.live\t2\tLive ticked\tBob <b@ex>\t"
                  "Sun, 27 Dec 2026 10:01:00 +0000\t<live-2@ex>\t\t"
                  "200\t2\tXref: mock comp.live:2\n"
                  "comp.live\t3\tLive three\tCarol <c@ex>\t"
                  "Sun, 27 Dec 2026 10:02:00 +0000\t<live-3@ex>\t\t"
                  "200\t2\tXref: mock comp.live:3\n")))
              (should
               (= 0 (call-process
                     nnusctl nil nil nil
                     "db" "import-tsv" tsv
                     "--server" "mock"
                     "--db" db)))
              ;; Tick article #2 before launching daemon.
              (should
               (= 0 (call-process
                     nnusctl nil nil nil
                     "mark" "--group" "1" "--nums" "2"
                     "--op" "tick" "--db" db)))
              (setq daemon
                    (start-process "nnusd-art-live" nil nnusd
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
                                        :name "nnus-art-probe"
                                        :family 'local
                                        :service sock
                                        :noquery t)))
                            (delete-process probe)
                            (setq ready t))
                        (file-error (sleep-for 0.02)))
                    (sleep-for 0.02)))
                (should ready))
              (let ((sbuf (nnus-summary-open :group 1 :all t)))
                (with-current-buffer sbuf
                  ;; Select #1 (fetches from loopback NNTP & marks read).
                  (nnus-summary-next-page)
                  (should (= nnus-summary--unread 2))
                  (with-current-buffer
                      (get-buffer nnus-article-buffer-name)
                    (goto-char (point-min))
                    (should (search-forward "https://example.org/one"
                                            nil t))
                    ;; Standard headers hide X-Extra-Test.
                    (goto-char (point-min))
                    (should-not (search-forward "X-Extra-Test" nil t)))
                  ;; `t' exposes X-Extra-Test.
                  (nnus-summary-toggle-header)
                  (with-current-buffer
                      (get-buffer nnus-article-buffer-name)
                    (goto-char (point-min))
                    (should (search-forward "X-Extra-Test" nil t)))
                  ;; `SPC' advances to ticked #2, keeping tick + unread.
                  (nnus-summary-next-page)
                  (should (= nnus-summary--unread 2))
                  (let ((r2 (nnus-summary--row-at-point)))
                    (should (/= (logand (nnus-summary--row-mflags r2)
                                        nnus-summary--mflag-ticked)
                                0)))
                  ;; `SPC' advances to #3 and caches it.
                  (nnus-summary-next-page)
                  (should (= nnus-summary--unread 1))
                  ;; Hot-cache `SPC' cruise timing (#1 -> #3 <= 30 ms).
                  (nnus-summary-beginning-of-buffer)
                  (let ((t0 (float-time)))
                    (nnus-summary-select-article nil t nil nil t t)
                    (let ((ms (* 1e3 (- (float-time) t0))))
                      (should (<= ms 30.0))))
                  (nnus-summary-exit)))
              (should
               (= 0 (call-process nnusctl nil nil nil
                                  "db" "verify" "--db" db))))
          (nnus-article-close)
          (nnus-ipc-close-connection)
          (setq display-buffer-alist orig-alist)
          (when (and mock-srv (process-live-p mock-srv))
            (delete-process mock-srv))
          (when (and daemon (process-live-p daemon))
            (signal-process daemon 'SIGTERM)
            (let ((deadline (+ (float-time) 2.0)))
              (while (and (process-live-p daemon)
                          (< (float-time) deadline))
                (sleep-for 0.02)))
            (when (process-live-p daemon)
              (delete-process daemon)))
          (ignore-errors (delete-directory dir t)))))))

(provide 'nnus-article-tests)
;;; nnus-article-tests.el ends here
