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
;; 27-assertion Article->Summary key delegation, `nnus-render-wrap-text'
;; zero-overwidth wrapping, raw diff rendering, quote folding, URL
;; collection/copy, cold async fetch with stale-reply discard,
;; cross-article search, and live `nnusd' end-to-end verification.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-article)
(require 'nnus-summary)
(require 'nnus-test-helpers)

(declare-function xwidget-get "xwidget" (xwidget prop))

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
  ;; Summary washing bindings (68 new + `W t`).
  (dolist (key '("C-c C-r"
                 "W E w" "W E e" "W E s" "W E A" "W E a" "W E m"
                 "W E l" "W E t"
                 "W T s" "W T i" "W T o" "W T e" "W T p" "W T l"
                 "W T u" "W T z"
                 "W M v" "W M h" "W M c" "W M w"
                 "W D F" "W D W" "W D D" "W D e"
                 "W G n" "W G u" "W G f"
                 "W H s" "W H c" "W H h" "W H a"
                 "W W C-c" "W W P" "W W B" "W W l" "W W C" "W W c"
                 "W W s" "W W b" "W W h" "W W a"
                 "W Y f" "W Y c" "W Y a" "W Y u"
                 "W i" "W U" "W d" "W a" "W v" "W m" "W r" "W l"
                 "W h" "W A" "W Z" "W 6" "W q" "W c" "W C" "W L"
                 "W Q" "W w" "W e" "W o" "W B" "W b"))
    (should (commandp (keymap-lookup nnus-summary-mode-map key))))
  ;; Article mode delegates the entire `W' prefix to Summary.
  (should (eq (keymap-lookup nnus-article-mode-map "W")
              #'nnus-article-read-summary-keys))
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
  ;; 1. `nnus-render-wrap-text' wraps ASCII, CJK, and quote <= 40.
  (let* ((prose (concat "This is a long English paragraph with\t"
                        "tabs and 中文连续字符测试字符串测试测试 "
                        "https://example.org/very/long/path/segment"))
         (wrapped (nnus-render-wrap-text prose 40))
         (qtext (concat "> > Quoted line that easily exceeds "
                        "forty display columns in total width"))
         (qwrapped (nnus-render-wrap-text qtext 40 'quote)))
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
         (quote-txt (concat "> q1\n> q2\n> q3\n> q4\n> q5\n"
                            "> q6\n> q7\n> q8\n> q9\n"))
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
                      (list :article_id 77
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
                                   :depth 1 :fold t :bytes l2 :lines 9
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
              ;; Diff line stays verbatim (> 120 chars unwrapped) with
              ;; 1ch safe-gap on column 0 and `diff-added' on content.
              (goto-char (point-min))
              (should (search-forward (concat "+" (make-string 120 ?b))
                                      nil t))
              (should (eq (get-text-property (match-beginning 0) 'face)
                          'diff-added))
              (should (eq (get-text-property (line-beginning-position)
                                             'face)
                          'default))
              ;; Quote >= 8 lines starts folded; button expands it.
              (goto-char (point-min))
              (should (search-forward "[+ 9 quoted lines" nil t))
              (push-button (match-beginning 0))
              (goto-char (point-min))
              (should (search-forward "> q9" nil t))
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
         (nnus-ipc-remote-wait-policy 'non-blocking)
         (nnus-summary-end-of-article-action 'next-unread)
         (rows (vector
                (vector 101 0 0
                        (logior nnus-mflag-unread
                                nnus-mflag-unseen
                                nnus-mflag-fetched)
                        1735000001 4 "Alice <a@ex>" "First" 0)
                (vector 102 0 0
                        (logior nnus-mflag-unread
                                nnus-mflag-unseen
                                nnus-mflag-fetched)
                        1735000002 4 "Bob <b@ex>" "Second needle" 0)
                (vector 103 0 0
                        (logior nnus-mflag-unread
                                nnus-mflag-unseen)
                        1735000003 4 "Carol <c@ex>" "Cold remote" 0)))
         (async-cbs nil)
         (get-calls nil)
         (sbuf nil))
    (cl-letf (((symbol-function 'nnus-ipc-ensure-connection)
               (lambda (&rest _) 'fake))
              ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
              ((symbol-function 'nnus-ipc-call-async)
               (lambda (_method params cb _err-cb &rest _)
                 (push (cons (plist-get params :article_id) cb) async-cbs)
                 1))
              ((symbol-function 'nnus-ipc-call)
               (lambda (method &optional params &rest _)
                 (pcase method
                   ("view.open"
                    (cons (list :view 9 :snap 1 :group_id 1 :group "g.art"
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
                    (let* ((aid (plist-get params :article_id))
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
                       (list :article_id aid :state 2 :mime_class 0
                             :headers hdrs
                             :parts (vector
                                     (list :id 1 :kind "text"
                                           :mime "text/plain"
                                           :fold :false :bytes blen
                                           :lines 1
                                           :blob (vector 0 blen)))
                             :unread (if (= aid 101) 2 1)
                             :mflags nnus-mflag-fetched
                             :thread '(:parent nil :root 101 :depth 0))
                       b)))
                   (_ (cons nil ""))))))
      (unwind-protect
          (progn
            (setq sbuf (nnus-summary-open :group 1 :all t :sync t))
            (with-current-buffer sbuf
              ;; 1st `SPC` selects row 0 (aid 101).
              (nnus-summary-next-page)
              (should (= nnus-summary-current-article 101))
              (should (= nnus-summary-unread 2))
              ;; 2nd `SPC` at end of short body advances to unread 102.
              (nnus-summary-next-page)
              (should (= nnus-summary-current-article 102))
              ;; `l` returns to 101; `G o` pops back cleanly.
              (nnus-summary-goto-last-article)
              (should (= nnus-summary-current-article 101))
              (nnus-summary-pop-article 1)
              (should (= nnus-summary-current-article 102))
              ;; `t` toggles full headers (`Message-ID` appears).
              (nnus-summary-toggle-header)
              (with-current-buffer (get-buffer nnus-article-buffer-name)
                (goto-char (point-min))
                (should (search-forward "Message-ID:" nil t)))
              ;; `M-s M-s` from row 0 locates MAGIC-TOKEN in aid 102.
              (nnus-summary-beginning-of-buffer)
              (let ((nnus-ipc-remote-wait-policy 'wait-explicit))
                (nnus-summary-search-article-forward "MAGIC-TOKEN"))
              (should (= nnus-summary-current-article 102))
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
              (should (= nnus-summary-current-article 101))
              ;; Deliver stale async reply for 103: must NOT overwrite
              ;; displayed aid 101!
              (let ((cb (cdr (car async-cbs)))
                    (b (encode-coding-string "Late 103\n" 'utf-8-unix)))
                (funcall cb
                         (list :article_id 103 :state 2 :mime_class 0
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
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live Article test")
      (let* ((dir (make-temp-file "nnus-art-live-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (nnus-ipc-remote-wait-policy 'wait-explicit)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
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
              (setq daemon (nnus-test-start-daemon
                            "nnusd-art-live" nnusd sock db))
              (let ((sbuf (nnus-summary-open :group 1 :all t)))
                (with-current-buffer sbuf
                  ;; Select #1 (fetches from loopback NNTP & marks read).
                  (nnus-summary-next-page)
                  (should (= nnus-summary-unread 2))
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
                  (should (= nnus-summary-unread 2))
                  (let ((r2 (nnus-summary-row-at-point)))
                    (should (/= (logand (nnus-summary-row-mflags r2)
                                        nnus-mflag-ticked)
                                0)))
                  ;; `SPC' advances to #3 and caches it.
                  (nnus-summary-next-page)
                  (should (= nnus-summary-unread 1))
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
          (nnus-test-stop-daemon daemon)
          (ignore-errors (delete-directory dir t)))))))

(ert-deftest nnus-article-wash-pure-display-toggles-p ()
  "Verify zero-RPC display toggles (`W H *', `W e', `W B', `W D *')."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-article-proportional-fonts nil)
         (nnus-article-display-buttonized t)
         (nnus-article-date-user-format "%Y-%m-%d")
         (sum (generate-new-buffer "*nnus-wash-disp-sum*"))
         (rpc-count 0)
         (body-txt (concat "Check *bold* /italic/ _under_ and "
                           "https://example.org/a/b/c here.\n"))
         (quote-txt "> q1\n")
         (sig-txt "-- \nSig\n")
         (html-txt "Rendered HTML line\n")
         (b1 (encode-coding-string body-txt 'utf-8-unix))
         (b2 (encode-coding-string quote-txt 'utf-8-unix))
         (b3 (encode-coding-string sig-txt 'utf-8-unix))
         (b4 (encode-coding-string html-txt 'utf-8-unix))
         (blob (concat b1 b2 b3 b4))
         (o1 0)
         (l1 (string-bytes b1))
         (o2 l1)
         (l2 (string-bytes b2))
         (o3 (+ l1 l2))
         (l3 (string-bytes b3))
         (o4 (+ o3 l3))
         (l4 (string-bytes b4)))
    (unwind-protect
        (cl-letf (((symbol-function 'nnus-ipc-call)
                   (lambda (method _params &rest _)
                     (should (equal method "article.get"))
                     (setq rpc-count (1+ rpc-count))
                     (cons
                      (list :article_id 88
                            :state 2
                            :mime_class 1
                            :date_epoch 1764583200
                            :headers [["From" "Alice <a@example.org>"]
                                      ["Date" "Mon, 01 Dec 2025 10:00:00 +0000"]
                                      ["Subject" "Display test"]]
                            :parts
                            (vector
                             (list :id 1 :kind "text" :mime "text/plain"
                                   :fold :false :bytes l1 :lines 1
                                   :blob (vector o1 l1))
                             (list :id 2 :kind "quote" :mime "text/plain"
                                   :depth 1 :fold :false :bytes l2
                                   :lines 1 :blob (vector o2 l2))
                             (list :id 3 :kind "signature"
                                   :mime "text/plain" :fold :false
                                   :bytes l3 :lines 2
                                   :blob (vector o3 l3))
                             (list :id 4 :kind "html-text"
                                   :mime "text/html" :fold :false
                                   :bytes l4 :lines 1
                                   :blob (vector o4 l4))
                             (list :id 5 :kind "attachment"
                                   :mime "application/pdf"
                                   :name "doc.pdf" :bytes 1024)
                             (list :id 6 :kind "image"
                                   :mime "image/png"
                                   :name "pic.png" :bytes 256))
                            :thread '(:parent nil :root 88 :depth 0))
                      blob))))
          (nnus-article-display sum 88 :sync t :select nil)
          (should (= rpc-count 1))
          (let ((abuf (get-buffer nnus-article-buffer-name)))
            (with-current-buffer abuf
              ;; `W e' emphasizes *bold*, /italic/, _under_ without
              ;; breaking the URL button.
              (nnus-article-emphasize)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "*bold*" nil t))
              (should (memq 'nnus-article-emphasis-bold
                            (let ((f (get-text-property
                                      (match-beginning 0) 'face)))
                              (if (listp f) f (list f)))))
              (goto-char (point-min))
              (should (search-forward "https://example.org/a/b/c"
                                      nil t))
              (should (button-at (match-beginning 0)))
              ;; `W H h/c/s/a' toggle faces with zero RPC.
              (nnus-article-highlight-headers)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (eq (get-text-property (point-min) 'face)
                          'default))
              (nnus-article-highlight-citation)
              (nnus-article-highlight-signature)
              (nnus-article-highlight)
              (should (= rpc-count 1))
              (should nnus-article--highlight-headers)
              (should nnus-article--highlight-citation)
              (should nnus-article--highlight-signature)
              ;; `W B' buttonizes email in From header.
              (nnus-article-add-buttons-to-head)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "a@example.org" nil t))
              (should (button-at (match-beginning 0)))
              ;; `W b' toggles body buttons off and on.
              (nnus-article-add-buttons)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "https://example.org/a/b/c"
                                      nil t))
              (should-not (button-at (match-beginning 0)))
              (nnus-article-add-buttons)
              ;; `W M h' toggles header attachment jump buttons off/on
              ;; (they now appear by default when attachments exist).
              (goto-char (point-min))
              (should (search-forward "[#5 doc.pdf" nil t))
              (nnus-article-buttonize-attachments-in-header)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should-not (search-forward "[#5 doc.pdf" nil t))
              (nnus-article-buttonize-attachments-in-header)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "[#5 doc.pdf" nil t))
              ;; `W D F' toggles proportional font on html-text.
              (nnus-article-toggle-fonts)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "Rendered HTML line" nil t))
              (should (eq (get-text-property (match-beginning 0) 'face)
                          'nnus-article-html-proportional))
              ;; `W D D' hides images, `W D W' shows them again.
              (nnus-article-remove-images)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should-not (search-forward "pic.png" nil t))
              (nnus-article-show-images)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "pic.png" nil t))
              ;; `W L' toggles truncate-lines.
              (let ((before truncate-lines))
                (nnus-article-toggle-truncate-lines)
                (should (eq truncate-lines (not before))))
              ;; `W T s' formats Date via `nnus-article-date-user-format'.
              (nnus-article-date-user)
              (should (= rpc-count 1))
              (goto-char (point-min))
              (should (search-forward "2025-12-01" nil t)))))
      (nnus-article-close)
      (when (buffer-live-p sum) (kill-buffer sum))
      (setq display-buffer-alist orig-alist))))

(ert-deftest nnus-article-live-daemon-washing-roundtrip-p ()
  "End-to-end live `nnusd' washing toggles, reset, and persistence."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live washing test")
      (let* ((dir (make-temp-file "nnus-wash-live-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "seed.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-summary-large-group-threshold nil)
             (nnus-ipc-remote-wait-policy 'wait-explicit)
             (nnus-article-verbose-headers nil)
             (orig-alist display-buffer-alist)
             (nnus-window--saved-config nil)
             (process-environment (nnus-test-sandbox-env dir))
             (raw1
              (concat
               "From: Alice   <alice@xn--mnchen-3ya.de>\r\n"
               "Newsgroups: comp.wash,comp.emacs\r\n"
               "Subject: [wash-list] =?UTF-8?B?5rWL6K+V?=\r\n"
               "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n"
               "Message-ID: <wash-1@ex>\r\n"
               "X-Verbose-Only: yes-verbose\r\n"
               "MIME-Version: 1.0\r\n"
               "Content-Type: multipart/alternative; boundary=\"W\"\r\n"
               "\r\n"
               "--W\r\n"
               "Content-Type: text/plain; charset=utf-8\r\n\r\n"
               "On Mon, Alice wrote:\r\n"
               "> short quote\r\n"
               "\r\n\r\n"
               "Uryyb \x1b[31mJbeyq\x1b[0m\x0c   \r\n"
               "~{Dc:C~} caf=C3=A9\r\n"
               "-- \r\n"
               "Sig line\r\n"
               "--W\r\n"
               "Content-Type: text/html; charset=utf-8\r\n\r\n"
               "<p><b>Hello</b> HTML</p>\r\n"
               "--W--\r\n"))
             (raw2
              (concat
               "From: Bob <b@ex>\r\n"
               "Newsgroups: comp.wash\r\n"
               "Subject: Second clean article\r\n"
               "Date: Mon, 01 Dec 2025 11:00:00 +0000\r\n"
               "Message-ID: <wash-2@ex>\r\n"
               "X-Verbose-Only: second-verbose\r\n"
               "Content-Type: text/plain; charset=utf-8\r\n\r\n"
               "Uryyb stays unrotated on next article.\r\n"))
             (articles (list (cons "<wash-1@ex>" raw1)
                             (cons "<wash-2@ex>" raw2)))
             (mock-srv nil)
             (mock-port nil)
             (daemon nil))
        (unwind-protect
            (progn
              (setq mock-srv
                    (make-network-process
                     :name "nnus-wash-mock-nntp"
                     :server t
                     :host "127.0.0.1"
                     :service 0
                     :family 'ipv4
                     :coding 'raw-text
                     :noquery t
                     :log (lambda (_s client _msg)
                            (process-send-string
                             client "201 mock ready\r\n"))
                     :filter
                     (lambda (proc chunk)
                       (dolist (line (split-string chunk "\r?\n" t))
                         (cond
                          ((string-match-p "\\`CAPABILITIES\\b" line)
                           (process-send-string
                            proc
                            "101 Caps:\r\nVERSION 2\r\nREADER\r\n.\r\n"))
                          ((string-match-p "\\`MODE READER\\b" line)
                           (process-send-string proc "201 ok\r\n"))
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
                                proc "430 missing\r\n"))))
                          ((string-match-p "\\`QUIT\\b" line)
                           (process-send-string proc "205 bye\r\n")
                           (delete-process proc))
                          (t
                           (process-send-string proc "500 err\r\n")))))))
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
                  "comp.wash\t1\t[wash-list] Test\tAlice\t"
                  "Mon, 01 Dec 2025 10:00:00 +0000\t<wash-1@ex>\t\t"
                  "400\t12\tXref: mock comp.wash:1\n"
                  "comp.wash\t2\tSecond clean article\tBob\t"
                  "Mon, 01 Dec 2025 11:00:00 +0000\t<wash-2@ex>\t\t"
                  "200\t3\tXref: mock comp.wash:2\n")))
              (should
               (= 0 (call-process
                     nnusctl nil nil nil
                     "db" "import-tsv" tsv
                     "--server" "mock"
                     "--db" db)))
              (setq daemon (nnus-test-start-daemon
                            "nnusd-wash-live" nnusd sock db))
              (let ((sbuf (nnus-summary-open :group 1 :all t)))
                (with-current-buffer sbuf
                  (nnus-summary-next-page)
                  (let ((abuf (get-buffer nnus-article-buffer-name)))
                    ;; `W r' ROT13 + `W A' ANSI + `W l' ^L + `W Z' HZ
                    ;; + `W q' QP + `W i' IDNA + `W W l' list id
                    ;; + `W W s' hide sig + `W W c' hide quote
                    ;; + `W T u' UT date + `W E w' header ws.
                    (nnus-summary-caesar-message)
                    (nnus-article-treat-ansi-sequences)
                    (nnus-summary-stop-page-breaking)
                    (nnus-article-decode-hz)
                    (nnus-article-de-quoted-unreadable)
                    (nnus-summary-idna-message)
                    (nnus-article-hide-list-identifiers)
                    (nnus-article-hide-signature)
                    (nnus-article-hide-citation)
                    (nnus-article-date-ut)
                    (nnus-article-remove-leading-whitespace)
                    (nnus-article-strip-multiple-blank-lines)
                    (with-current-buffer abuf
                      (let ((txt (buffer-string)))
                        (should (string-match-p "Hello World" txt))
                        (should (string-match-p "münchen\\.de" txt))
                        (should (string-match-p
                                 "Mon, 01 Dec 2025 10:00:00 UT" txt))
                        (should-not (string-match-p "\\[wash-list\\]" txt))
                        (should-not (string-match-p "Sig line" txt))
                        (should (string-match-p "\\[\\+ 1 quoted line" txt))
                        (should-not (string-match-p "\n\n\n" txt))
                        (should-not (string-match-p "\x0c" txt))))
                    ;; `W h' shows raw HTML source; `W h' toggles back.
                    (nnus-article-wash-html)
                    (with-current-buffer abuf
                      (should (string-match-p "<p><b>Hello</b>"
                                              (buffer-string))))
                    (nnus-article-wash-html)
                    ;; `W M v' shows both alternatives; `W W h' hides hdrs.
                    (nnus-article-view-all-parts)
                    (nnus-article-hide-headers)
                    (with-current-buffer abuf
                      (should-not (string-match-p "^[ ]*From:"
                                                  (buffer-string))))
                    ;; `g' resets all transient washes cleanly.
                    (nnus-summary-show-article)
                    (with-current-buffer abuf
                      (let ((txt (buffer-string)))
                        (should (string-match-p "^[ ]*From:" txt))
                        (should (string-match-p "Uryyb" txt))))
                    ;; `W v' enables persistent verbose headers across next.
                    (nnus-summary-verbose-headers)
                    (with-current-buffer abuf
                      (should (string-match-p "yes-verbose"
                                              (buffer-string))))
                    (nnus-summary-caesar-message)
                    (nnus-summary-next-article 1)
                    (with-current-buffer abuf
                      (let ((txt (buffer-string)))
                        (should (string-match-p "second-verbose" txt))
                        (should (string-match-p
                                 "Uryyb stays unrotated" txt))))))
                (nnus-summary-exit)))
          (nnus-article-close)
          (nnus-ipc-close-connection)
          (setq nnus-article-verbose-headers nil
                display-buffer-alist orig-alist)
          (when (and mock-srv (process-live-p mock-srv))
            (delete-process mock-srv))
          (nnus-test-stop-daemon daemon)
          (ignore-errors (delete-directory dir t)))))))

(ert-deftest nnus-article-mime-and-save-keymap-audit-p ()
  "All 40 MIME part, button, and saving bindings resolve cleanly."
  (let ((sum-expected
         '(("C-o" . nnus-summary-save-article-mail)
           ("o" . nnus-summary-save-article)
           ("O o" . nnus-summary-save-article)
           ("O m" . nnus-summary-save-article-mail)
           ("O f" . nnus-summary-save-article-file)
           ("O F" . nnus-summary-write-article-file)
           ("O b" . nnus-summary-save-article-body-file)
           ("O B" . nnus-summary-write-article-body-file)
           ("O p" . nnus-summary-pipe-output)
           ("|" . nnus-summary-pipe-output)
           ("X m" . nnus-summary-save-parts)
           ("b" . nnus-article-view-part)
           ("W M b" . nnus-article-view-part)
           ("K v" . nnus-article-view-part)
           ("K b" . nnus-summary-display-buttonized)
           ("K j" . nnus-article-jump-to-part)
           ("K o" . nnus-article-save-part)
           ("K O" . nnus-article-save-part-and-strip)
           ("K c" . nnus-article-copy-part)
           ("K i" . nnus-article-inline-part)
           ("K e" . nnus-article-view-part-externally)
           ("K t" . nnus-article-view-part-as-type)
           ("K C" . nnus-article-view-part-as-charset)
           ("K |" . nnus-article-pipe-part)
           ("K H" . nnus-article-browse-html-article)
           ("K m" . nnus-summary-repair-multipart)))
        (btn-expected
         '(("RET" . nnus-article-press-button)
           ("<mouse-2>" . nnus-article-push-button)
           ("<down-mouse-3>" . nnus-mime-button-menu)
           ("." . nnus-mime-action-on-part)
           ("|" . nnus-mime-pipe-part)
           ("e" . nnus-mime-view-part-externally)
           ("E" . nnus-mime-view-part-internally)
           ("i" . nnus-mime-inline-part)
           ("c" . nnus-mime-copy-part)
           ("C-o" . nnus-mime-save-part-and-strip)
           ("o" . nnus-mime-save-part)
           ("C" . nnus-mime-view-part-as-charset)
           ("t" . nnus-mime-view-part-as-type)
           ("v" . nnus-mime-view-part))))
    (dolist (pair sum-expected)
      (should (eq (keymap-lookup nnus-summary-mode-map (car pair))
                  (cdr pair))))
    (dolist (pair btn-expected)
      (should (eq (keymap-lookup nnus-article-mime-button-map
                                 (car pair))
                  (cdr pair))))
    (dolist (pfx '("K" "O" "X" "b" "o" "C-o" "|"))
      (should (eq (keymap-lookup nnus-article-mode-map pfx)
                  #'nnus-article-read-summary-keys)))))

(ert-deftest nnus-article-charset-completion-category-p ()
  "MIME charset completion declares custom category (not MULE charset)."
  (let* ((table (nnus-mime-charset-completion-table))
         (meta (completion-metadata "" table nil)))
    (should (eq (completion-metadata-get meta 'category)
                'nnus-mime-charset))
    (should (equal (sort (all-completions "gb" table) #'string<)
                   '("gb18030" "gbk")))
    (should (member "utf-8" (all-completions "" table)))))

(ert-deftest nnus-article-live-mime-parts-buttons-and-saving-p ()
  "End-to-end MIME parts, buttons, saving, repair, and `X m' via nnusd."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live MIME parts test")
      (let* ((dir (make-temp-file "nnus-mime-live-" t))
             (db (expand-file-name "meta.sqlite" dir))
             (sock (expand-file-name "nnusd.sock" dir))
             (tsv (expand-file-name "ov.tsv" dir))
             (out-dir (expand-file-name "saved" dir))
             (orig-alist display-buffer-alist)
             (nnus-ipc-socket-file sock)
             (nnus-ipc-remote-wait-policy 'wait-explicit)
             (nnus-summary-large-group-threshold nil)
             (nnus-summary-auto-select-first nil)
             (nnus-mime-save-directory out-dir)
             (nnus-window--saved-config nil)
             (gbk-b64 (base64-encode-string
                       (unibyte-string #xd6 #xd0 #xce #xc4 #xb8 #xbd
                                       #xbc #xfe)
                       t))
             (tiny-png-b64
              (concat
               "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQV"
               "R42mP8/x8AAwMCAO+ip1sAAAAASUVORK5CYII="))
             (raw1
              (concat
               "From: Alice <alice@example.org>\r\n"
               "Newsgroups: comp.mime\r\n"
               "Subject: Rich MIME bundle\r\n"
               "Date: Mon, 01 Dec 2025 10:00:00 +0000\r\n"
               "Message-ID: <mime-1@ex>\r\n"
               "MIME-Version: 1.0\r\n"
               "Content-Type: multipart/mixed; boundary=\"MIX\"\r\n\r\n"
               "--MIX\r\n"
               "Content-Type: text/plain; charset=utf-8\r\n\r\n"
               "From line in body for mbox escaping.\r\n"
               "--MIX\r\n"
               "Content-Type: application/pdf; name=\"spec.pdf\"\r\n"
               "Content-Disposition: attachment; filename=\"spec.pdf\"\r\n"
               "Content-Transfer-Encoding: base64\r\n\r\n"
               "JVBERi0xLjQKJVRlc3QK\r\n"
               "--MIX\r\n"
               "Content-Type: application/octet-stream; "
               "name=\"gbk-note.txt\"\r\n"
               "Content-Disposition: attachment; "
               "filename=\"gbk-note.txt\"\r\n"
               "Content-Transfer-Encoding: base64\r\n\r\n"
               gbk-b64 "\r\n"
               "--MIX\r\n"
               "Content-Type: multipart/related; boundary=\"REL\"\r\n\r\n"
               "--REL\r\n"
               "Content-Type: text/html; charset=utf-8\r\n\r\n"
               "<p>See <img src=\"cid:logo@ex\"> HTML</p>\r\n"
               "--REL\r\n"
               "Content-Type: image/png; name=\"logo.png\"\r\n"
               "Content-ID: <logo@ex>\r\n"
               "Content-Transfer-Encoding: base64\r\n\r\n"
               tiny-png-b64 "\r\n"
               "--REL--\r\n"
               "--MIX--\r\n"))
             (raw2
              (concat
               "From: Bob <bob@example.org>\r\n"
               "Newsgroups: comp.mime\r\n"
               "Subject: Broken multipart missing header\r\n"
               "Date: Mon, 01 Dec 2025 11:00:00 +0000\r\n"
               "Message-ID: <mime-2@ex>\r\n\r\n"
               "--BROKEN77\r\n"
               "Content-Type: text/plain; charset=utf-8\r\n\r\n"
               "Body inside broken multipart.\r\n"
               "--BROKEN77\r\n"
               "Content-Type: application/pdf; name=\"repaired.pdf\"\r\n"
               "Content-Disposition: attachment; "
               "filename=\"repaired.pdf\"\r\n"
               "Content-Transfer-Encoding: base64\r\n\r\n"
               "JVBERi0xLjQK\r\n"
               "--BROKEN77--\r\n"))
             (articles (list (cons "<mime-1@ex>" raw1)
                             (cons "<mime-2@ex>" raw2)))
             (mock-srv nil)
             (mock-port nil)
             (daemon nil)
             (copy-buf nil))
        (make-directory out-dir t)
        (let ((process-environment (nnus-test-sandbox-env dir)))
          (unwind-protect
              (progn
                (setq mock-srv
                      (make-network-process
                       :name "nnus-mime-mock-nntp"
                       :server t
                       :host "127.0.0.1"
                       :service 0
                       :family 'ipv4
                       :coding 'raw-text
                       :noquery t
                       :log (lambda (_s client _msg)
                              (process-send-string
                               client "201 mock ready\r\n"))
                       :filter
                       (lambda (proc chunk)
                         (dolist (line (split-string chunk "\r?\n" t))
                           (cond
                            ((string-match-p "\\`CAPABILITIES\\b" line)
                             (process-send-string
                              proc
                              "101 Caps:\r\nVERSION 2\r\nREADER\r\n.\r\n"))
                            ((string-match-p "\\`MODE READER\\b" line)
                             (process-send-string proc "201 ok\r\n"))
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
                                  proc "430 missing\r\n"))))
                            ((string-match-p "\\`QUIT\\b" line)
                             (process-send-string proc "205 bye\r\n")
                             (delete-process proc))
                            (t
                             (process-send-string proc "500 err\r\n")))))))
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
                    "comp.mime\t1\tRich MIME bundle\tAlice\t"
                    "Mon, 01 Dec 2025 10:00:00 +0000\t<mime-1@ex>\t\t"
                    "600\t20\tXref: mock comp.mime:1\n"
                    "comp.mime\t2\tBroken multipart missing header\tBob\t"
                    "Mon, 01 Dec 2025 11:00:00 +0000\t<mime-2@ex>\t\t"
                    "350\t12\tXref: mock comp.mime:2\n")))
                (should
                 (= 0 (call-process
                       nnusctl nil nil nil
                       "db" "import-tsv" tsv
                       "--server" "mock"
                       "--db" db)))
                (setq daemon (nnus-test-start-daemon
                              "nnusd-mime-live" nnusd sock db))
                (let ((sbuf (nnus-summary-open :group 1 :all t)))
                  (with-current-buffer sbuf
                    (nnus-summary-next-page)
                    (let ((abuf (get-buffer nnus-article-buffer-name)))
                      ;; `K b' buttonizes every part.
                      (nnus-summary-display-buttonized)
                      (with-current-buffer abuf
                        (let ((txt (buffer-string)))
                          (should (string-match-p "\\[1\\. text/plain" txt))
                          (should (string-match-p
                                   "\\[2\\. application/pdf; spec\\.pdf"
                                   txt))))
                      ;; `K j' jumps to part 2 button with button map.
                      (nnus-article-jump-to-part 2)
                      (with-current-buffer abuf
                        (should (eql (get-text-property
                                      (point) 'nnus-part-id)
                                     2))
                        (should (eq (get-text-property (point) 'keymap)
                                    nnus-article-mime-button-map))
                        ;; `C-o' on read-only NNTP refuses cleanly.
                        (should-error
                         (nnus-mime-save-part-and-strip)
                         :type 'user-error)
                        ;; `o' saves PDF part cleanly.
                        (let ((pdf-out (expand-file-name
                                        "btn-spec.pdf" out-dir)))
                          (nnus-mime-save-part pdf-out)
                          (should (file-exists-p pdf-out))
                          (with-temp-buffer
                            (insert-file-contents-literally pdf-out)
                            (should (string-prefix-p
                                     "%PDF-1.4\n" (buffer-string))))))
                      ;; `K O' refuses cleanly on read-only group.
                      (should-error
                       (nnus-article-save-part-and-strip 2)
                       :type 'user-error)
                      ;; `K C' decodes GBK part #3 to UTF-8 inline.
                      (nnus-article-view-part-as-charset 3 "gbk")
                      (with-current-buffer abuf
                        (should (string-match-p "中文附件" (buffer-string))))
                      ;; `K i' toggles part #3 inline off cleanly.
                      (nnus-article-inline-part 3)
                      (with-current-buffer abuf
                        (should-not (string-match-p
                                     "中文附件" (buffer-string))))
                      ;; `K c' copies part #2 into a dedicated buffer.
                      (setq copy-buf (nnus-article-copy-part 2))
                      (should (buffer-live-p copy-buf))
                      (with-current-buffer copy-buf
                        (should (string-prefix-p
                                 "%PDF-1.4\n" (buffer-string))))
                      ;; Close copied buffer and return to Summary window.
                      (kill-buffer copy-buf)
                      (setq copy-buf nil)
                      (pop-to-buffer sbuf)
                      ;; `K |' pipes part #2 bytes into `wc -c'.
                      (nnus-test-wait-pipe-done
                       (nnus-article-pipe-part 2 "wc -c"))
                      (with-current-buffer "*Shell Command Output*"
                        (should (= (string-to-number
                                    (string-trim (buffer-string)))
                                   15)))
                      ;; Without XDG_RUNTIME_DIR (stripped by sandbox),
                      ;; `K H' and `K e' refuse `/tmp' fallback cleanly.
                      (should-error
                       (nnus-article-browse-html-article)
                       :type 'user-error)
                      (should-error
                       (nnus-article-view-part-externally 2)
                       :type 'user-error)
                      ;; Mocked tmpfs stage reply verifies `K H' URL.
                      (let ((opened nil)
                            (fake-html (expand-file-name
                                        "staged.html" out-dir)))
                        (with-temp-file fake-html
                          (insert "<p>OK</p>"))
                        (cl-letf (((symbol-function 'nnus-ipc-call)
                                   (lambda (_m _p)
                                     (cons (list :mode "stage"
                                                 :file fake-html)
                                           "")))
                                  ((symbol-function 'browse-url)
                                   (lambda (u &rest _) (setq opened u))))
                          (nnus-article-browse-html-article)
                          (should (equal opened
                                         (concat "file://" fake-html)))))
                      ;; `o' / `O m' / `O f' / `O F' / `O b' / `O B' / `|'
                      (let ((mb (expand-file-name "art.mbox" out-dir))
                            (rf (expand-file-name "art.raw" out-dir))
                            (bf (expand-file-name "art.body" out-dir)))
                        (nnus-summary-save-article nil mb)
                        (with-temp-buffer
                          (insert-file-contents mb)
                          (should (string-match-p
                                   "^From alice@example\\.org "
                                   (buffer-string)))
                          (should (string-match-p
                                   "\n>From line in body"
                                   (buffer-string))))
                        ;; Saved secondary mark `S' is now set in Summary.
                        (let ((row (nnus-summary-row-at-point)))
                          (should (/= (logand
                                       (nnus-summary-row-mflags row)
                                       nnus-mflag-saved)
                                      0)))
                        (nnus-summary-write-article-file nil rf)
                        (nnus-summary-save-article-file nil rf)
                        (with-temp-buffer
                          (insert-file-contents rf)
                          (should (= (count-matches
                                      "^Message-ID: <mime-1@ex>"
                                      (point-min) (point-max))
                                     2)))
                        (nnus-summary-write-article-body-file nil bf)
                        (nnus-summary-save-article-body-file nil bf)
                        (with-temp-buffer
                          (insert-file-contents bf)
                          (should-not (string-match-p
                                       "^Subject:" (buffer-string)))
                          (should (string-match-p
                                   "From line in body" (buffer-string))))
                        (nnus-test-wait-pipe-done
                         (nnus-summary-pipe-output
                          nil "grep -c '^Subject:'"))
                        (with-current-buffer "*Shell Command Output*"
                          (should (= (string-to-number
                                      (string-trim (buffer-string)))
                                     1))))
                      ;; `X m' batch extracts PDF parts into directory.
                      (let ((xm-dir (expand-file-name "xm" out-dir)))
                        (should (= (nnus-summary-save-parts
                                    "application/pdf" xm-dir)
                                   1))
                        (should (file-exists-p
                                 (expand-file-name "spec.pdf" xm-dir))))
                      ;; Article #2: `K m' repairs broken multipart.
                      (nnus-summary-next-article 1)
                      (nnus-summary-repair-multipart)
                      (with-current-buffer abuf
                        (should (string-match-p
                                 "repaired\\.pdf" (buffer-string))))))
                  (nnus-summary-exit)))
            (when (buffer-live-p copy-buf)
              (kill-buffer copy-buf))
            (nnus-article-close)
            (nnus-ipc-close-connection)
            (setq display-buffer-alist orig-alist)
            (when (and mock-srv (process-live-p mock-srv))
              (delete-process mock-srv))
            (nnus-test-stop-daemon daemon)
            (ignore-errors (delete-directory dir t))))))))

(ert-deftest nnus-article-refer-keymap-audit-p ()
  "All 7 referral bindings and Message-ID parsers match specification."
  (dolist (pair '(("^" . nnus-summary-refer-parent-article)
                  ("A ^" . nnus-summary-refer-parent-article)
                  ("A r" . nnus-summary-refer-parent-article)
                  ("A R" . nnus-summary-refer-references)
                  ("A T" . nnus-summary-refer-thread)
                  ("M-^" . nnus-summary-refer-article)))
    (should (eq (keymap-lookup nnus-summary-mode-map (car pair))
                (cdr pair))))
  ;; Article own key `C-c ^' and delegated `^', `A', `M-^'.
  (should (eq (keymap-lookup nnus-article-mode-map "C-c ^")
              #'nnus-article-refer-article))
  (should (member "C-c ^" nnus-article--own-keys))
  (dolist (k '("^" "A" "M-^"))
    (should (eq (keymap-lookup nnus-article-mode-map k)
                #'nnus-article-read-summary-keys)))
  ;; Message-ID normalization (brackets, whitespace, `news:', `%40').
  (should (equal (nnus-summary--normalize-message-id "a@b.test")
                 "<a@b.test>"))
  (should (equal (nnus-summary--normalize-message-id " <a@b.test> ")
                 "<a@b.test>"))
  (should (equal (nnus-summary--normalize-message-id "news:a@b.test")
                 "<a@b.test>"))
  (should (equal (nnus-summary--normalize-message-id "a%40b.test")
                 "<a@b.test>"))
  (should-error (nnus-summary--normalize-message-id "   ")
                :type 'user-error)
  (should-error (nnus-summary--normalize-message-id "bad id@b.test")
                :type 'user-error)
  ;; Line scanner for `C-c ^'.
  (with-temp-buffer
    (insert "See <first@lab.test> and news:second@lab.test.\n"
            "Plain line without any reference.\n"
            "<wrapped-long-id@example.test\n> trailing.\n")
    (goto-char (point-min))
    (should (equal (nnus-article--message-id-at-point)
                   "<first@lab.test>"))
    (search-forward "first")
    (should (equal (nnus-article--message-id-at-point)
                   "<first@lab.test>"))
    (search-forward "news:")
    (should (equal (nnus-article--message-id-at-point)
                   "<second@lab.test>"))
    (forward-line 1)
    (should-not (nnus-article--message-id-at-point))
    (forward-line 1)
    (search-forward "wrapped-long")
    (should (equal (nnus-article--message-id-at-point)
                   "<wrapped-long-id@example.test>"))))

(defun nnus-article-tests--wait-refer (sbuf &optional timeout)
  "Pump Emacs events until SBUF finishes referral or TIMEOUT elapses."
  (let ((deadline (+ (float-time) (or timeout 5.0))))
    (while (and (< (float-time) deadline)
                (buffer-live-p sbuf)
                (buffer-local-value 'nnus-summary-refer-pending sbuf))
      (accept-process-output nil 0.02)
      (sleep-for 0.01))
    ;; Also pump async `article.get' display if an article is loading.
    (while (and (< (float-time) deadline)
                (let ((abuf (get-buffer nnus-article-buffer-name)))
                  (and (buffer-live-p abuf)
                       (let ((st (buffer-local-value
                                  'nnus-article--status abuf)))
                         (and (stringp st)
                              (string-prefix-p "Loading" st))))))
      (accept-process-output nil 0.02)
      (sleep-for 0.01))))

(ert-deftest nnus-article-live-refer-parent-thread-mid-and-430-p ()
  "Live `nnusd' + mock NNTP verifies all 7 refer keys and 430 cooldown."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live refer test")
      (let* ((dir (make-temp-file "nnus-refer-live-" t))
             (sock (expand-file-name "nnusd.sock" dir))
             (db (expand-file-name "meta.sqlite" dir))
             (tsv (expand-file-name "refer.tsv" dir))
             (nnus-ipc-socket-file sock)
             (nnus-ipc-auto-start nil)
             (nnus-ipc-remote-wait-policy 'non-blocking)
             (nnus-summary-large-group-threshold nil)
             (nnus-summary-auto-select-first nil)
             (orig-alist display-buffer-alist)
             (articles
              (list
               (cons "<grand@lab.test>"
                     (concat
                      "From: Alice <a@lab.test>\r\n"
                      "Subject: Grandparent root\r\n"
                      "Date: Mon, 01 Jun 2026 10:00:00 +0000\r\n"
                      "Message-ID: <grand@lab.test>\r\n\r\n"
                      "Grandparent body mentioning "
                      "<cited-body@lab.test>.\r\n"))
               (cons "<parent@lab.test>"
                     (concat
                      "From: Bob <b@lab.test>\r\n"
                      "Subject: Re: Grandparent root\r\n"
                      "Date: Mon, 01 Jun 2026 10:10:00 +0000\r\n"
                      "Message-ID: <parent@lab.test>\r\n"
                      "References: <grand@lab.test>\r\n\r\n"
                      "Parent body text.\r\n"))
               (cons "<leaf@lab.test>"
                     (concat
                      "From: Carol <c@lab.test>\r\n"
                      "Subject: Re: Grandparent root\r\n"
                      "Date: Mon, 01 Jun 2026 10:20:00 +0000\r\n"
                      "Message-ID: <leaf@lab.test>\r\n"
                      "References: <grand@lab.test> "
                      "<parent@lab.test>\r\n\r\n"
                      "Leaf body text.\r\n"))
               (cons "<t-root@lab.test>"
                     (concat
                      "From: Dave <d@lab.test>\r\n"
                      "Subject: Thread root\r\n"
                      "Date: Mon, 01 Jun 2026 11:00:00 +0000\r\n"
                      "Message-ID: <t-root@lab.test>\r\n\r\n"
                      "Thread root body.\r\n"))
               (cons "<t-rep1@lab.test>"
                     (concat
                      "From: Eve <e@lab.test>\r\n"
                      "Subject: Re: Thread root\r\n"
                      "Date: Mon, 01 Jun 2026 11:05:00 +0000\r\n"
                      "Message-ID: <t-rep1@lab.test>\r\n"
                      "References: <t-root@lab.test>\r\n\r\n"
                      "Reply 1 in lab.\r\n"))
               (cons "<t-rep2@lab.test>"
                     (concat
                      "From: Frank <f@lab.test>\r\n"
                      "Subject: Re: Thread root\r\n"
                      "Date: Mon, 01 Jun 2026 11:10:00 +0000\r\n"
                      "Message-ID: <t-rep2@lab.test>\r\n"
                      "References: <t-root@lab.test>\r\n\r\n"
                      "Cross-group reply in other.\r\n"))
               (cons "<cited-body@lab.test>"
                     (concat
                      "From: Grace <g@lab.test>\r\n"
                      "Subject: Cited from body\r\n"
                      "Date: Mon, 01 Jun 2026 12:00:00 +0000\r\n"
                      "Message-ID: <cited-body@lab.test>\r\n\r\n"
                      "Body reached via C-c ^.\r\n"))
               (cons "<ext-only@lab.test>"
                     (concat
                      "From: Heidi <h@lab.test>\r\n"
                      "Subject: External by Message-ID\r\n"
                      "Date: Mon, 01 Jun 2026 12:30:00 +0000\r\n"
                      "Message-ID: <ext-only@lab.test>\r\n\r\n"
                      "Body reached via M-^.\r\n"))))
             (requested-mids nil)
             (mock-srv nil)
             (mock-port nil)
             (daemon nil))
        (let ((process-environment (nnus-test-sandbox-env dir)))
          (unwind-protect
              (progn
                (setq mock-srv
                      (make-network-process
                       :name "nnus-refer-mock-nntp"
                       :server t
                       :host "127.0.0.1"
                       :service 0
                       :family 'ipv4
                       :coding 'raw-text
                       :noquery t
                       :log (lambda (_s client _msg)
                              (process-send-string
                               client "201 mock ready\r\n"))
                       :filter
                       (lambda (proc chunk)
                         (dolist (line (split-string chunk "\r?\n" t))
                           (cond
                            ((string-match-p "\\`CAPABILITIES\\b" line)
                             (process-send-string
                              proc
                              "101 Caps:\r\nVERSION 2\r\nREADER\r\n.\r\n"))
                            ((string-match-p "\\`MODE READER\\b" line)
                             (process-send-string proc "201 ok\r\n"))
                            ((string-match "\\`ARTICLE \\(<[^>]+>\\)"
                                           line)
                             (let* ((mid (match-string 1 line))
                                    (raw (cdr (assoc mid articles))))
                               (push mid requested-mids)
                               (if raw
                                   (process-send-string
                                    proc
                                    (concat "220 0 " mid "\r\n"
                                            raw ".\r\n"))
                                 (process-send-string
                                  proc "430 missing\r\n"))))
                            ((string-match-p "\\`QUIT\\b" line)
                             (process-send-string proc "205 bye\r\n")
                             (delete-process proc))
                            (t
                             (process-send-string
                              proc "500 err\r\n")))))))
                (setq mock-port (process-contact mock-srv :service))
                (let ((cfg-dir (expand-file-name "nnus" dir)))
                  (make-directory cfg-dir t)
                  (with-temp-file (expand-file-name "config.toml" cfg-dir)
                    (insert
                     (format
                      (concat "[servers.mock-srv]\n"
                              "kind = \"nntp\"\n"
                              "host = \"127.0.0.1\"\n"
                              "port = %d\n"
                              "tls = \"none\"\n"
                              "compress = \"off\"\n")
                      mock-port))))
                (with-temp-file tsv
                  (insert
                   (concat
                    "comp.refer.lab\t1\tRe: Grandparent root\tCarol\t"
                    "Mon, 01 Jun 2026 10:20:00 +0000\t<leaf@lab.test>\t"
                    "<grand@lab.test> <parent@lab.test>\t200\t5\t"
                    "Xref: mock-srv comp.refer.lab:1\n"
                    "comp.refer.lab\t2\tThread root\tDave\t"
                    "Mon, 01 Jun 2026 11:00:00 +0000\t"
                    "<t-root@lab.test>\t\t200\t5\t"
                    "Xref: mock-srv comp.refer.lab:2\n"
                    "comp.refer.lab\t3\tRe: Thread root\tEve\t"
                    "Mon, 01 Jun 2026 11:05:00 +0000\t"
                    "<t-rep1@lab.test>\t<t-root@lab.test>\t200\t5\t"
                    "Xref: mock-srv comp.refer.lab:3\n"
                    "comp.refer.other\t1\tRe: Thread root\tFrank\t"
                    "Mon, 01 Jun 2026 11:10:00 +0000\t"
                    "<t-rep2@lab.test>\t<t-root@lab.test>\t200\t5\t"
                    "Xref: mock-srv comp.refer.other:1\n")))
                (should
                 (= 0 (call-process
                       nnusctl nil nil nil
                       "db" "import-tsv" tsv
                       "--server" "mock-srv"
                       "--db" db)))
                ;; Mark artnum 2 (`<t-root@lab.test>`) read so unread
                ;; view hides it initially.
                (should
                 (= 0 (call-process
                       nnusctl nil nil nil
                       "mark" "--group" "1"
                       "--op" "read" "--nums" "2"
                       "--db" db)))
                (setq daemon (nnus-test-start-daemon
                              "nnusd-refer-live" nnusd sock db))
                (let ((sbuf (nnus-summary-open :group 1 :all nil
                                               :sync t)))
                  (with-current-buffer sbuf
                    ;; Initially unread view shows leaf (1) and rep1 (3).
                    (should (= nnus-summary-total 2))
                    ;; 1. `-2 ^' on leaf jumps straight to grandparent,
                    ;;    never fetching `<parent@lab.test>'.
                    (nnus-summary-goto-subject 1)
                    (nnus-summary-refer-parent-article -2)
                    (nnus-article-tests--wait-refer sbuf)
                    (should (member "<grand@lab.test>" requested-mids))
                    (should-not (member "<parent@lab.test>"
                                        requested-mids))
                    (let ((abuf (get-buffer nnus-article-buffer-name)))
                      (should (buffer-live-p abuf))
                      (with-current-buffer abuf
                        (should (string-match-p
                                 "Grandparent body" (buffer-string)))
                        ;; 2. `C-c ^' in `*nnus-article*' extracts
                        ;;    `<cited-body@lab.test>' from body.
                        (goto-char (point-min))
                        (search-forward "cited-body")
                        (nnus-article-refer-article)))
                    (nnus-article-tests--wait-refer sbuf)
                    (with-current-buffer
                        (get-buffer nnus-article-buffer-name)
                      (should (string-match-p
                               "Body reached via C-c \\^"
                               (buffer-string))))
                    ;; 3. `A R' on leaf fetches `<parent@lab.test>' and
                    ;;    keeps point on leaf.
                    (nnus-summary-goto-subject 1)
                    (let ((leaf-aid (nnus-summary-aid-at-point)))
                      (nnus-summary-refer-references)
                      (nnus-article-tests--wait-refer sbuf)
                      (should (member "<parent@lab.test>"
                                      requested-mids))
                      (should (eql (nnus-summary-aid-at-point)
                                   leaf-aid)))
                    ;; 4. `A T' on rep1 pulls read `<t-root>' locally
                    ;;    without cross-group `<t-rep2>'; `C-u A T'
                    ;;    pulls cross-group `<t-rep2>'.
                    (nnus-summary-goto-subject 3)
                    (let ((rep1-aid (nnus-summary-aid-at-point))
                          (tot-before nnus-summary-total))
                      (nnus-summary-refer-thread nil)
                      (should (> nnus-summary-total tot-before))
                      (should (eql (nnus-summary-aid-at-point)
                                   rep1-aid))
                      (let ((tot-grp nnus-summary-total))
                        (nnus-summary-refer-thread '(4))
                        (should (= nnus-summary-total
                                   (1+ tot-grp)))
                        (should (eql (nnus-summary-aid-at-point)
                                     rep1-aid))))
                    ;; 5. `M-^' and `j <mid>' fetch/select external ID.
                    (nnus-summary-refer-article "ext-only@lab.test")
                    (nnus-article-tests--wait-refer sbuf)
                    (with-current-buffer
                        (get-buffer nnus-article-buffer-name)
                      (should (string-match-p
                               "Body reached via M-\\^"
                               (buffer-string))))
                    (nnus-summary-goto-subject 1)
                    (nnus-summary-goto-article "<ext-only@lab.test>")
                    (nnus-article-tests--wait-refer sbuf)
                    (with-current-buffer
                        (get-buffer nnus-article-buffer-name)
                      (should (string-match-p
                               "Body reached via M-\\^"
                               (buffer-string))))
                    ;; 6. `430` cooldown blocks repeat NNTP request.
                    (nnus-summary-refer-article "<missing-430@lab.test>")
                    (nnus-article-tests--wait-refer sbuf)
                    (let ((cnt-after-first (length requested-mids)))
                      (should (member "<missing-430@lab.test>"
                                      requested-mids))
                      (nnus-summary-refer-article
                       "<missing-430@lab.test>")
                      (should-not nnus-summary-refer-pending)
                      (should (= (length requested-mids)
                                 cnt-after-first))))
                  (nnus-summary-exit)))
            (nnus-article-close)
            (nnus-ipc-close-connection)
            (setq display-buffer-alist orig-alist)
            (when (and mock-srv (process-live-p mock-srv))
              (delete-process mock-srv))
            (nnus-test-stop-daemon daemon)
            (ignore-errors (delete-directory dir t))))))))

(ert-deftest nnus-article-pipe-nonblocking-p ()
  "Verify shell piping returns immediately without blocking Emacs."
  (let* ((out-name "*nnus-pipe-nonblock-test*")
         (t0 (float-time))
         (proc (nnus-mime-pipe-bytes-to-command
                "hello-async" "sleep 0.25 && wc -c" out-name))
         (elapsed-ms (* 1000.0 (- (float-time) t0))))
    (unwind-protect
        (progn
          (should (processp proc))
          (should (< elapsed-ms 30.0))
          (nnus-test-wait-pipe-done proc 3.0)
          (with-current-buffer out-name
            (should (= (string-to-number (string-trim (buffer-string)))
                       11))))
      (when (and (processp proc) (process-live-p proc))
        (delete-process proc))
      (when (get-buffer out-name)
        (kill-buffer out-name)))))

(ert-deftest nnus-article-card-pills-quote-threshold-and-hooks-p ()
  "Verify header cards, ordered headers, pills, quote threshold, hooks."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-article-visible-headers '("Date" "Subject" "From"))
         (nnus-article-header-style 'card)
         (nnus-article-quote-fold-lines 8)
         (nnus-article-default-wash '(header-attachments emphasize))
         (prepared 0)
         (nnus-article-prepare-hook
          (list (lambda () (setq prepared (1+ prepared)))))
         (sum (generate-new-buffer "*nnus-art-card-sum*"))
         (short-q "> a\n> b\n> c\n")
         (long-q "> 1\n> 2\n> 3\n> 4\n> 5\n> 6\n> 7\n> 8\n> 9\n")
         (b1 (encode-coding-string "Hello *world*\n" 'utf-8-unix))
         (b2 (encode-coding-string short-q 'utf-8-unix))
         (b3 (encode-coding-string long-q 'utf-8-unix))
         (blob (concat b1 b2 b3)))
    (unwind-protect
        (cl-letf (((symbol-function 'nnus-ipc-call)
                   (lambda (method _params &rest _)
                     (should (equal method "article.get"))
                     (cons
                      (list :article_id 99
                            :state 2
                            :mime_class nnus-mime-class-attachment
                            :date_epoch 1767000000
                            :headers [["From" "Alice <a@ex>"]
                                      ["X-Noise" "hidden"]
                                      ["Subject" "Card Test"]
                                      ["Date" "Mon, 29 Dec 2025"]]
                            :parts
                            (vector
                             (list :id 1 :kind "text" :mime "text/plain"
                                   :fold :false :bytes (string-bytes b1)
                                   :lines 1
                                   :blob (vector 0 (string-bytes b1)))
                             (list :id 2 :kind "quote" :mime "text/plain"
                                   :depth 1 :fold t
                                   :bytes (string-bytes b2) :lines 3
                                   :blob (vector (string-bytes b1)
                                                 (string-bytes b2)))
                             (list :id 3 :kind "quote" :mime "text/plain"
                                   :depth 2 :fold t
                                   :bytes (string-bytes b3) :lines 9
                                   :blob (vector (+ (string-bytes b1)
                                                    (string-bytes b2))
                                                 (string-bytes b3)))
                             (list :id 4 :kind "attachment"
                                   :mime "application/pdf"
                                   :name "report.pdf"
                                   :bytes 2097152)))
                      blob))))
          (nnus-article-display sum 99 :sync t :select nil)
          (should (= prepared 1))
          (let ((abuf (get-buffer nnus-article-buffer-name)))
            (should (buffer-live-p abuf))
            (with-current-buffer abuf
              (should (consp header-line-format))
              (let ((hl (nnus-article--render-header-line)))
                (should (string-match-p "Article" hl))
                (should (string-match-p "Card Test" hl))
                (should (string-match-p "1 att" hl)))
              (let ((txt (buffer-substring-no-properties
                          (point-min) (point-max))))
                ;; Ordered visible headers exclude X-Noise and keep order.
                (should-not (string-match-p "X-Noise" txt))
                (should (< (string-match "Date:" txt)
                           (string-match "Subject:" txt)))
                (should (< (string-match "Subject:" txt)
                           (string-match "From:" txt)))
                ;; Attachment header pill shows human-readable MiB.
                (should (string-match-p
                         "\\[#4 report\\.pdf (2\\.0 MiB)\\]" txt))
                ;; Short quote (< 8 lines) stays expanded; 9-line folds.
                (should (string-match-p "> c" txt))
                (should (string-match-p "\\[\\+ 9 quoted lines" txt))))))
      (nnus-article-close)
      (when (buffer-live-p sum) (kill-buffer sum))
      (setq display-buffer-alist orig-alist))))

(ert-deftest nnus-article-modern-layout-security-and-tty-p ()
  "Verify option validators, header rules, quote bars, MIDs, and TTY."
  ;; 1. Option `:set' validators reject invalid values cleanly.
  (should-error
   (funcall (get 'nnus-article-boring-headers 'custom-set)
            'nnus-article-boring-headers '(bogus))
   :type 'user-error)
  (should-error
   (funcall (get 'nnus-article-max-prose-width 'custom-set)
            'nnus-article-max-prose-width 12)
   :type 'user-error)
  (should-error
   (funcall (get 'nnus-article-html-renderer 'custom-set)
            'nnus-article-html-renderer 'invalid)
   :type 'user-error)
  (should-error
   (funcall (get 'nnus-article-xwidget-max-height-ratio 'custom-set)
            'nnus-article-xwidget-max-height-ratio 0.1)
   :type 'user-error)
  (should-error
   (funcall (get 'nnus-article-block-remote-images 'custom-set)
            'nnus-article-block-remote-images 'maybe)
   :type 'user-error)
  (should-error
   (funcall (get 'nnus-article-html-dark-mode 'custom-set)
            'nnus-article-html-dark-mode 'sepia)
   :type 'user-error)
  ;; 2. Boring headers suppressed in standard mode, kept in all mode.
  (let* ((hdrs '(("From" . "Alice <a@ex.org>")
                 ("Reply-To" . "a@ex.org")
                 ("Newsgroups" . "comp.emacs,comp.lang.lisp")
                 ("Followup-To" . "comp.emacs, comp.lang.lisp")
                 ("Cc" . "")
                 ("Subject" . "Hello")))
         (std (nnus-article-format-filter-headers
               hdrs nnus-article-visible-headers
               '(empty reply-to followup-to) nil))
         (all (nnus-article-format-filter-headers
               hdrs nnus-article-visible-headers
               '(empty reply-to followup-to) t)))
    (should-not (assoc "Reply-To" std))
    (should-not (assoc "Followup-To" std))
    (should-not (assoc "Cc" std))
    (should (= (length all) 6)))
  ;; 3. Crosspost, routing, and date semantic header faces.
  (should (eq (nnus-article-format-header-face
               "Newsgroups" "comp.emacs,gnu.emacs.help")
              'nnus-article-header-crosspost))
  (should (eq (nnus-article-format-header-face "Followup-To" "poster")
              'nnus-article-header-routing))
  (should (eq (nnus-article-format-header-face "Date" "Mon, 1 Dec")
              'nnus-article-header-date))
  ;; 4. Suspicious header detection (display spoof, Bidi, Punycode IDN).
  (let ((warns (nnus-article-format-suspicious-headers
                (list (cons "From"
                            (concat "ceo@trusted.org "
                                    "\u202E<evil@xn--phish-9sa.test>"))
                      (cons "Subject" "Urgent")))))
    (should (= (length warns) 3)))
  ;; 5. GUI 92ch prose cap + vertical quote bars vs TTY full width + `>'.
  (should (= (nnus-article-format-prose-width 140 92 t) 92))
  (should (= (nnus-article-format-prose-width 140 92 nil) 136))
  (should (equal (nnus-article-format-pad-line 0.22 nil) ""))
  (should-not (string-empty-p (nnus-article-format-pad-line 0.22 t)))
  (let* ((qpart (list :id 2 :kind "quote" :depth 2
                      :text "> top\n>> nested\n"))
         (gui-q (plist-get
                 (nnus-article-format-prose
                  qpart (list :width 80 :max-prose-width 92
                              :quote-bar t :gstyle 'unicode
                              :graphic-p t :highlight-citation t))
                 :text))
         (tty-q (plist-get
                 (nnus-article-format-prose
                  qpart (list :width 80 :max-prose-width 92
                              :quote-bar t :gstyle 'ascii
                              :graphic-p nil :highlight-citation t))
                 :text)))
    (should (string-match-p "│ top" gui-q))
    (should (string-match-p "│ │ nested" gui-q))
    (should (string-match-p "> top" tty-q))
    (should (string-match-p ">> nested" tty-q))
    (should-not (string-match-p "│" tty-q)))
  ;; 6. Attribution line face + enhanced folded quote summary.
  (should (nnus-article-format-attribution-line-p
           "On Mon, Alice Dev <a@ex.org> wrote:"))
  (should (equal (nnus-article-format-extract-author
                  "On Mon, Alice Dev <a@ex.org> wrote:")
                 "Alice Dev"))
  (let ((fl (nnus-article-format-fold-label
             (list :kind "quote" :lines 12 :bytes 480)
             'unicode "Alice Dev")))
    (should (string-match-p "▸ Quoted from Alice Dev · 12 lines · 480 B"
                            fl)))
  ;; 7. Cryptographic dual-boundary visual primitive + undownloaded MIME.
  (let ((cb-s (plist-get
               (nnus-article-format-crypto-boundary
                'start 'good "OpenPGP Signed" 80 'unicode t
                "Key: ABCD1234" t)
               :text))
        (cb-e (plist-get
               (nnus-article-format-crypto-boundary
                'end 'good "OpenPGP Signed" 80 'unicode t)
               :text))
        (mb (plist-get
             (nnus-article-format-mime-button
              (list :id 3 :mime "application/pdf" :name "big.pdf"
                    :bytes 2048 :undownloaded t)
              80 'ascii nil)
             :text)))
    (should (string-match-p "OpenPGP Signed" cb-s))
    (should (string-match-p "Key: ABCD1234" cb-s))
    (should (string-match-p "content below is NOT signed" cb-e))
    (should (string-match-p "not downloaded (A C to fetch)" mb)))
  ;; 8. Three-tier HTML routing + no-xwidget degradation + zero pixel-width.
  (let ((px-calls 0)
        (rich-part (list :id 4 :kind "html-text" :bytes 8192
                         :html-meta (list :rich t :remote-images 2
                                          :tracking-pixels 1
                                          :remote-domains '("cdn.ex")))))
    (cl-letf (((symbol-function 'string-pixel-width)
               (lambda (&rest _) (setq px-calls (1+ px-calls)) 0))
              ((symbol-function 'display-graphic-p)
               (lambda (&optional _) nil)))
      (should (eq (nnus-article-html-choose-renderer rich-part 'auto)
                  'text))
      (should (eq (nnus-article-html-choose-renderer rich-part 'webkit)
                  'text)))
    (cl-letf (((symbol-function 'string-pixel-width)
               (lambda (&rest _) (setq px-calls (1+ px-calls)) 0))
              ((symbol-function 'display-graphic-p)
               (lambda (&optional _) t))
              ((symbol-function 'nnus-article-html-webkit-available-p)
               (lambda (&optional _) nil))
              ((symbol-function 'nnus-article-html-shr-available-p)
               (lambda () t)))
      (should (eq (nnus-article-html-choose-renderer rich-part 'webkit)
                  'shr))
      (should (eq (nnus-article-html-choose-renderer rich-part 'auto)
                  'shr))
      (let* ((bar (nnus-article-html-switcher-bar
                   (list :active 'shr :width 80 :gstyle 'unicode
                         :graphic-p t :webkit-ok nil :shr-ok t
                         :part-id 4)))
             (priv (nnus-article-html-privacy-banner
                    (plist-get rich-part :html-meta) t 80 'unicode t)))
        (should (string-match-p "shr\\*" (plist-get bar :text)))
        (should-not (string-match-p "WebKit" (plist-get bar :text)))
        (should (string-match-p "blocked 2 remote images"
                                (plist-get priv :text)))
        (should (string-match-p "stripped 1 tracking pixel"
                                (plist-get priv :text)))))
    ;; Remote image policy: block by default even on feed; feed-only-allow
    ;; permits feed only; per-article override always wins.
    (should (nnus-article-html-block-remote-p t "feed" nil))
    (should-not (nnus-article-html-block-remote-p
                 'feed-only-allow "feed" nil))
    (should (nnus-article-html-block-remote-p
             'feed-only-allow "imap" nil))
    (should-not (nnus-article-html-block-remote-p t "imap" 'allow))
    (should (nnus-article-html-block-remote-p nil "feed" 'block))
    ;; Live CSS generator produces theme-derived variables cleanly.
    (let ((css (nnus-article-html-build-css nil)))
      (should (string-match-p "--nnus-bg:" css))
      (should (string-match-p "\\.nnus-img-placeholder" css)))
    ;; Zero `string-pixel-width' calls during entire format pass.
    (should (= px-calls 0)))
  ;; 9. Full render verifies `<mid@host>' button referral and 0 px-width.
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (sum (generate-new-buffer "*nnus-art-mid-sum*"))
         (referred nil)
         (px-calls 0)
         (body "On Mon, Alice wrote:\nSee <ref-99@ex.org> for patch.\n")
         (b1 (encode-coding-string body 'utf-8-unix)))
    (unwind-protect
        (cl-letf (((symbol-function 'string-pixel-width)
                   (lambda (&rest _) (setq px-calls (1+ px-calls)) 0))
                  ((symbol-function 'nnus-summary-refer-article)
                   (lambda (mid) (setq referred mid)))
                  ((symbol-function 'nnus-ipc-call)
                   (lambda (_m _p &rest _)
                     (cons
                      (list :article_id 123
                            :state 2
                            :mime_class 0
                            :headers
                            [["From" "Alice <a@ex.org>"]
                             ["Subject" "Ref test"]]
                            :parts
                            (vector
                             (list :id 1 :kind "text" :mime "text/plain"
                                   :fold :false :bytes (string-bytes b1)
                                   :lines 2
                                   :blob (vector 0 (string-bytes b1)))))
                      b1))))
          (nnus-article-display sum 123 :sync t :select nil)
          (with-current-buffer (get-buffer nnus-article-buffer-name)
            (goto-char (point-min))
            (should (search-forward "<ref-99@ex.org>" nil t))
            (should (button-at (match-beginning 0)))
            (push-button (match-beginning 0))
            (should (equal referred "<ref-99@ex.org>"))
            (nnus-article--render-header-line))
          (should (= px-calls 0)))
      (nnus-article-close)
      (when (buffer-live-p sum) (kill-buffer sum))
      (setq display-buffer-alist orig-alist))))

(ert-deftest nnus-article-html-xwidget-privacy-scroll-and-cleanup-p ()
  "Verify xwidget lifecycle, policy intercept, scroll takeover, and W D W."
  (let* ((orig-alist display-buffer-alist)
         (nnus-window--saved-config nil)
         (nnus-article-html-renderer 'webkit)
         (nnus-article-block-remote-images t)
         (sum (generate-new-buffer "*nnus-art-xw-sum*"))
         (props (make-hash-table :test 'eq))
         (live-xws nil)
         (killed-xws nil)
         (zombies-reaped 0)
         (query-flags nil)
         (loaded-htmls nil)
         (scripts-run nil)
         (browsed-urls nil)
         (embed-calls nil)
         (next-xw-id 0)
         (html-src "<html><body><p>Rich</p></body></html>"))
    (unwind-protect
        (cl-letf
            (((symbol-function 'display-graphic-p) (lambda (&optional _) t))
             ((symbol-function 'color-name-to-rgb)
              (lambda (name &optional _frame)
                (if (equal name "unspecified-fg")
                    '(0.1 0.1 0.1)
                  '(1.0 1.0 1.0))))
             ((symbol-function 'nnus-article-html-webkit-available-p)
              (lambda (&optional _) t))
             ((symbol-function 'nnus-ipc-connected-p) (lambda () t))
             ((symbol-function 'xwidget-insert)
              (lambda (pos _type _title _w _h &optional _args)
                (setq next-xw-id (1+ next-xw-id))
                (let ((xw (intern (format "mock-xw-%d" next-xw-id))))
                  (push xw live-xws)
                  (put-text-property pos (1+ pos) 'display
                                     (list 'xwidget :xwidget xw))
                  xw)))
             ((symbol-function 'xwidget-live-p)
              (lambda (xw) (and (memq xw live-xws) t)))
             ((symbol-function 'kill-xwidget)
              (lambda (xw)
                (setq live-xws (delq xw live-xws))
                (push xw killed-xws)))
             ((symbol-function 'xwidget-delete-zombies)
              (lambda () (setq zombies-reaped (1+ zombies-reaped))))
             ((symbol-function 'get-buffer-xwidgets)
              (lambda (_buf) (copy-sequence live-xws)))
             ((symbol-function 'set-xwidget-query-on-exit-flag)
              (lambda (xw flag) (push (cons xw flag) query-flags)))
             ((symbol-function 'xwidget-put)
              (lambda (xw k v)
                (puthash xw (plist-put (gethash xw props) k v) props)))
             ((symbol-function 'xwidget-get)
              (lambda (xw k) (plist-get (gethash xw props) k)))
             ((symbol-function 'xwidget-resize)
              (lambda (_xw _w _h) nil))
             ((symbol-function 'xwidget-webkit-load-html)
              (lambda (xw html &optional _base)
                (push (cons xw html) loaded-htmls)))
             ((symbol-function 'xwidget-webkit-execute-script)
              (lambda (xw js &optional cb)
                (push (cons xw js) scripts-run)
                (when (functionp cb)
                  (let ((last-input-event
                         (list 'xwidget-event xw 'javascript-callback
                               cb 1200)))
                    (funcall (xwidget-get xw 'callback)
                             xw 'javascript-callback)))))
             ((symbol-function 'browse-url)
              (lambda (url &rest _) (push url browsed-urls)))
             ((symbol-function 'pos-visible-in-window-p)
              (lambda (&rest _) t))
             ((symbol-function 'nnus-mime-fetch-embed-html)
              (lambda (aid pid allow-remote on-ok &optional _on-err _rep)
                (push (list aid pid allow-remote) embed-calls)
                (funcall on-ok
                         (list :mode "blob"
                               :file nil
                               :html html-src
                               :notice nil
                               :bytes (string-bytes html-src)
                               :degraded nil))))
             ((symbol-function 'nnus-ipc-call)
              (lambda (_m params &rest _)
                (let* ((aid (plist-get params :article_id))
                       (txt (encode-coding-string "Fallback" 'utf-8-unix)))
                  (cons
                   (list :article_id aid
                         :state 2
                         :mime_class 2
                         :headers [["From" "News <n@ex.org>"]
                                   ["Subject" (format "Art %d" aid)]]
                         :parts
                         (vector
                          (list :id 1 :kind "html-text" :mime "text/html"
                                :fold :false :bytes 4096 :lines 4
                                :html_meta
                                (list :rich t :has_plain_alt :false
                                      :remote_images 2 :tracking_pixels 1
                                      :remote_domains ["cdn.ex"]
                                      :cid_images 0)
                                :blob (vector 0 (string-bytes txt)))))
                   txt)))))
          ;; 1. Open article 501: triggers async embed-html (blocked),
          ;;    mounts xwidget, keeps major-mode = `nnus-article-mode'.
          (nnus-article-display sum 501 :sync t :select nil)
          (let ((abuf (get-buffer nnus-article-buffer-name)))
            (should (buffer-live-p abuf))
            (with-current-buffer abuf
              (should (eq major-mode 'nnus-article-mode))
              (should (= (length embed-calls) 1))
              (should (equal (car embed-calls) '(501 1 nil)))
              (should (= (nnus-article-html-xwidget-count abuf) 1))
              (let* ((xw (car live-xws))
                     (cb (xwidget-get xw 'callback)))
                (should (equal (assq xw query-flags) (cons xw nil)))
                (should (string-match-p "nnus-theme-css"
                                        (cdr (car loaded-htmls))))
                ;; 2. load-changed measures scrollHeight (1200) -> capped,
                ;;    enabling SPC/DEL inner scroll takeover before buffer.
                (let ((last-input-event
                       (list 'xwidget-event xw 'load-changed
                             "load-finished")))
                  (funcall cb xw 'load-changed))
                (should (string-match-p "\\[Expand\\]" (buffer-string)))
                (should (nnus-article-html-scroll-xwidget abuf 'down))
                (should (string-match-p "window\\.scrollTo"
                                        (cdr (car scripts-run))))
                (should (nnus-article-html-scroll-xwidget abuf 'up))
                (should-not (nnus-article-html-scroll-xwidget abuf 'up))
                ;; Expand toggles to full height and removes inner scroll.
                (should (nnus-article-html-toggle-expand abuf 1))
                (should (string-match-p "\\[Collapse\\]" (buffer-string)))
                (should-not (nnus-article-html-scroll-xwidget abuf 'down))
                ;; 3. decide-policy intercepts external link -> browse-url
                ;;    and reloads local sanitized HTML.
                (let ((reloads-before (length loaded-htmls))
                      (last-input-event
                       (list 'xwidget-event xw 'decide-policy
                             "https://gnu.org/nnus")))
                  (funcall cb xw 'decide-policy)
                  (should (equal (car browsed-urls)
                                 "https://gnu.org/nnus"))
                  (should (> (length loaded-htmls) reloads-before)))
                ;; download-callback is silently suppressed.
                (should-not (funcall cb xw 'download-callback)))
              ;; 4. Light paper toggle restyles live xwidget.
              (let ((scripts-before (length scripts-run)))
                (nnus-article-toggle-html-paper)
                (should (> (length scripts-run) scripts-before)))
              ;; 5. W D W releases remote images for current article only.
              (nnus-article-show-images)
              (should (equal (car embed-calls) '(501 1 t)))
              ;; 6. Switching to article 502 resets remote-image policy
              ;;    back to blocked AND kills previous xwidget cleanly.
              (nnus-article-display sum 502 :sync t :select nil)
              (should (equal (car embed-calls) '(502 1 nil)))
              (should (= (length live-xws) 1))
              (should (>= (length killed-xws) 2))
              (should (>= zombies-reaped 2)))
            ;; 7. Closing / killing buffer leaves zero live xwidgets.
            (nnus-article-close)
            (should (null live-xws))
            (should (>= zombies-reaped 3))))
      (nnus-article-close)
      (when (buffer-live-p sum) (kill-buffer sum))
      (setq display-buffer-alist orig-alist))))

(ert-deftest nnus-article-live-daemon-embed-html-and-meta-p ()
  "End-to-end live `nnusd' test for `html_meta', headers, and `embed-html'."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (if (not (and nnusd nnusctl))
        (ert-skip "Set NNUSD_BIN to run live embed-html test")
      (let* ((dir (make-temp-file "nnus-embed-live-" t))
             (db (expand-file-name "meta.sqlite" dir))
             (sock (expand-file-name "nnusd.sock" dir))
             (tsv (expand-file-name "ov.tsv" dir))
             (orig-alist display-buffer-alist)
             (nnus-ipc-socket-file sock)
             (nnus-ipc-remote-wait-policy 'wait-explicit)
             (nnus-summary-large-group-threshold nil)
             (nnus-summary-auto-select-first nil)
             (nnus-window--saved-config nil)
             (raw-html
              (concat
               "From: LWN <lwn@example.org>\r\n"
               "Newsgroups: comp.feed\r\n"
               "Subject: Kernel Weekly\r\n"
               "Date: Sun, 27 Dec 2026 10:00:00 +0000\r\n"
               "Message-ID: <embed-live-1@ex>\r\n"
               "X-Nnus-Feed-Link: https://lwn.net/Articles/777/\r\n"
               "Archived-At: <https://lists.gnu.org/archive/777>\r\n"
               "MIME-Version: 1.0\r\n"
               "Content-Type: text/html; charset=utf-8\r\n\r\n"
               "<script>alert(1)</script>"
               "<table><tr><td>A</td><td>B</td></tr></table>"
               "<img src=\"https://cdn.example.org/h.png\" alt=\"Hero\">"
               "<img src=\"https://trk.evil/p.gif\" width=\"1\" height=\"1\">"
               "<p>Hello embedded HTML.</p>\r\n"))
             (mock-srv nil)
             (mock-port nil)
             (daemon nil))
        (let ((process-environment (nnus-test-sandbox-env dir)))
          (unwind-protect
              (progn
                (setq mock-srv
                      (make-network-process
                       :name "nnus-embed-mock-nntp"
                       :server t
                       :host "127.0.0.1"
                       :service 0
                       :family 'ipv4
                       :coding 'raw-text
                       :noquery t
                       :log (lambda (_s client _msg)
                              (process-send-string
                               client "201 mock ready\r\n"))
                       :filter
                       (lambda (proc chunk)
                         (dolist (line (split-string chunk "\r?\n" t))
                           (cond
                            ((string-match-p "\\`CAPABILITIES\\b" line)
                             (process-send-string
                              proc
                              "101 Caps:\r\nVERSION 2\r\nREADER\r\n.\r\n"))
                            ((string-match-p "\\`MODE READER\\b" line)
                             (process-send-string proc "201 ok\r\n"))
                            ((string-match "\\`ARTICLE \\(<[^>]+>\\)"
                                           line)
                             (process-send-string
                              proc
                              (concat "220 0 <embed-live-1@ex>\r\n"
                                      raw-html ".\r\n")))
                            ((string-match-p "\\`QUIT\\b" line)
                             (process-send-string proc "205 bye\r\n")
                             (delete-process proc))
                            (t
                             (process-send-string proc "500 err\r\n")))))))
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
                    "comp.feed\t1\tKernel Weekly\tLWN\t"
                    "Sun, 27 Dec 2026 10:00:00 +0000\t<embed-live-1@ex>\t\t"
                    "400\t10\tXref: mock comp.feed:1\n")))
                (should (= 0 (call-process
                              nnusctl nil nil nil
                              "db" "import-tsv" tsv
                              "--server" "mock" "--db" db)))
                (setq daemon (nnus-test-start-daemon
                              "nnusd-embed-live" nnusd sock db))
                (let ((sbuf (nnus-summary-open :group 1 :all t)))
                  (with-current-buffer sbuf
                    (nnus-summary-next-page)
                    (let ((abuf (get-buffer nnus-article-buffer-name)))
                      (with-current-buffer abuf
                        (let ((txt (buffer-string)))
                          (should (string-match-p
                                   "https://lwn\\.net/Articles/777/" txt))
                          (should (string-match-p
                                   "https://lists\\.gnu\\.org/archive/777"
                                   txt))
                          (should (string-match-p "blocked 1 remote image"
                                                  txt))
                          (should (string-match-p
                                   "stripped 1 tracking[[:space:]\n]+pixel"
                                   txt)))
                        ;; Async embed-html roundtrip (blocked vs allowed).
                        (let ((got-blocked nil)
                              (got-allowed nil))
                          (nnus-mime-fetch-embed-html
                           1 1 nil
                           (lambda (p) (setq got-blocked p)))
                          (nnus-mime-fetch-embed-html
                           1 1 t
                           (lambda (p) (setq got-allowed p)))
                          (let ((deadline (+ (float-time) 5.0)))
                            (while (and (or (null got-blocked)
                                            (null got-allowed))
                                        (< (float-time) deadline))
                              (accept-process-output nil 0.02)))
                          (should got-blocked)
                          (should got-allowed)
                          (should (equal (plist-get got-blocked :mode)
                                         "blob"))
                          (should (string-match-p
                                   "\\[Blocked image: Hero\\]"
                                   (plist-get got-blocked :html)))
                          (should-not (string-match-p
                                       "<script\\|trk\\.evil"
                                       (plist-get got-blocked :html)))
                          (should (string-match-p
                                   "https://cdn\\.example\\.org/h\\.png"
                                   (plist-get got-allowed :html)))
                          (should-not (string-match-p
                                       "<script\\|trk\\.evil"
                                       (plist-get got-allowed :html)))))))
                  (nnus-summary-exit)))
            (nnus-article-close)
            (nnus-ipc-close-connection)
            (setq display-buffer-alist orig-alist)
            (when (and mock-srv (process-live-p mock-srv))
              (delete-process mock-srv))
            (nnus-test-stop-daemon daemon)
            (ignore-errors (delete-directory dir t))))))))

(ert-deftest nnus-article-refer-wrapped-margin-mid-p ()
  "Verify `nnus-article-refer-article' reconstructs wrapped `<id@host>'."
  (let ((captured nil))
    (with-temp-buffer
      (cl-letf (((symbol-function 'nnus-article-summary-buffer)
                 (lambda () (current-buffer)))
                ((symbol-function 'nnus-summary-refer-article)
                 (lambda (mid) (setq captured mid))))
        (insert "  Body citing <ref-cited\n  @example.test> inline.\n")
        (goto-char (point-min))
        (should (search-forward "ref-cited" nil t))
        (nnus-article-refer-article)
        (should (equal captured "<ref-cited@example.test>"))
        (erase-buffer)
        (setq captured nil)
        (insert "  │ Quoted <ref-quoted\n  │ @example.test> here.\n")
        (goto-char (point-min))
        (should (search-forward "ref-quoted" nil t))
        (nnus-article-refer-article)
        (should (equal captured "<ref-quoted@example.test>"))))))

(provide 'nnus-article-tests)
;;; nnus-article-tests.el ends here
