;;; nnus-search-tests.el --- ERT tests for Tantivy search and search groups -*- lexical-binding: t; -*-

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

;; Keymap reflection and live-daemon ERT tests for ephemeral and
;; persistent search groups (`G G', `G g', Server `G', `C-c C-p'),
;; origin warping (`A W'), and body/header Tantivy limits (`/ b',
;; `/ h').

;;; Code:

(require 'ert)
(require 'nnus-article)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-test-helpers)

(ert-deftest nnus-search-keymap-audit ()
  "Verify all seven search bindings and Article delegation."
  (should (eq (keymap-lookup nnus-group-mode-map "G G")
              #'nnus-group-read-ephemeral-search-group))
  (should (eq (keymap-lookup nnus-group-mode-map "G g")
              #'nnus-group-make-search-group))
  (should (eq (keymap-lookup nnus-server-mode-map "G")
              #'nnus-server-read-ephemeral-search-group))
  (should (eq (keymap-lookup nnus-summary-mode-map "C-c C-p")
              #'nnus-summary-make-group-from-search))
  (should (eq (keymap-lookup nnus-summary-mode-map "A W")
              #'nnus-warp-to-article))
  (should (eq (keymap-lookup nnus-summary-mode-map "/ b")
              #'nnus-summary-limit-to-bodies))
  (should (eq (keymap-lookup nnus-summary-mode-map "/ h")
              #'nnus-summary-limit-to-headers))
  ;; Article mode delegates `A' and `/' prefixes automatically.
  (should (eq (keymap-lookup nnus-article-mode-map "A")
              #'nnus-article-read-summary-keys))
  (should (eq (keymap-lookup nnus-article-mode-map "/")
              #'nnus-article-read-summary-keys))
  ;; Confirm no forbidden `C-c C-g' binding was introduced.
  (should-not (keymap-lookup nnus-group-mode-map "C-c C-g"))
  (should-not (keymap-lookup nnus-server-mode-map "C-c C-g"))
  (should-not (keymap-lookup nnus-summary-mode-map "C-c C-g")))

(defun nnus-search-test--seed-tsv (tsv-file)
  "Write deterministic multi-group overview rows into TSV-FILE."
  (with-temp-file tsv-file
    (insert
     (concat
      "comp.search.rust\t1\tPatch json_parse_buffer speedup\t"
      "Alice <alice@gnu.org>\tMon, 12 Jan 2026 10:00:00 +0000\t"
      "<el1@lab.org>\t\t420\t12\n"
      "comp.search.rust\t2\tRe: Patch json_parse_buffer speedup\t"
      "Bob <bob@gnu.org>\tMon, 12 Jan 2026 12:00:00 +0000\t"
      "<el2@lab.org>\t<el1@lab.org>\t260\t8\n"
      "comp.search.cjk\t1\t中文搜索与持久主题归档\t"
      "Wei <wei@example.org>\tTue, 13 Jan 2026 09:00:00 +0000\t"
      "<el3@lab.org>\t\t280\t9\n"))))

(ert-deftest nnus-search-live-end-to-end ()
  "Verify ephemeral search, saved search groups, warping, and limits."
  (let* ((nnusd (nnus-test-find-nnusd))
         (nnusctl (nnus-test-find-nnusctl nnusd)))
    (skip-unless (and nnusd nnusctl))
    (let* ((dir (make-temp-file "nnus-el-search-" t))
           (db (expand-file-name "meta.sqlite" dir))
           (cfg (expand-file-name "config.toml" dir))
           (sock (expand-file-name "nnusd.sock" dir))
           (tsv (expand-file-name "seed.tsv" dir))
           (process-environment (nnus-test-sandbox-env dir))
           (nnus-socket-file sock)
           (nnus-ipc-auto-start nil)
           (nnus-large-newsgroup nil)
           (nnus-large-ephemeral-newsgroup nil)
           (daemon nil))
      (unwind-protect
          (progn
            (with-temp-file cfg (insert ""))
            (nnus-search-test--seed-tsv tsv)
            (should (= 0 (call-process
                          nnusctl nil nil nil
                          "db" "import-tsv" tsv
                          "--server" "lab-nntp"
                          "--db" db)))
            (should (= 0 (call-process
                          nnusctl nil nil nil
                          "index" "rebuild"
                          "--db" db)))
            (setq daemon
                  (nnus-test-start-daemon
                   "nnus-search-ert" nnusd sock db cfg))
            (nnus-ipc-ensure-connection)

            ;; 1. Group `G G' ephemeral search (C-u searches all).
            (let ((gbuf (nnus-group-open t)))
              (with-current-buffer gbuf
                (let ((sbuf (nnus-group-read-ephemeral-search-group
                             "中文搜索" '(4))))
                  (should (nnus-test-wait-summary-open sbuf 5.0))
                  (with-current-buffer sbuf
                    (should (= nnus-summary--total 1))
                    (should (equal nnus-summary--search-query
                                   "中文搜索"))
                    (should (vectorp nnus-summary--origins))
                    (should (= (length nnus-summary--origins) 1))
                    (should (equal
                             (aref (aref nnus-summary--origins 0) 1)
                             "comp.search.cjk"))

                    ;; 2. `C-c C-p' persists the active search view.
                    (let ((saved (nnus-summary-make-group-from-search
                                  "cjk-saved")))
                      (should (integerp (plist-get saved :gid)))
                      (should (equal (plist-get saved :server)
                                     "local")))

                    ;; 3. `A W' warps to the origin group at that aid.
                    (let ((hit-aid (nnus-summary--aid-at-point)))
                      (nnus-warp-to-article)
                      (should (nnus-test-wait-summary-open sbuf 5.0))
                      (should (equal nnus-summary--group-name
                                     "comp.search.cjk"))
                      (should (eql (nnus-summary--aid-at-point)
                                   hit-aid))
                      (should-not nnus-summary--search-query)
                      ;; `C-c C-p' outside a search view signals error.
                      (should-error
                       (nnus-summary-make-group-from-search "bad")
                       :type 'user-error))
                    (nnus-summary-exit))))

              ;; 4. Group `G g' creates a persistent search group and
              ;;    selecting it opens the saved search results.
              (with-current-buffer gbuf
                (let* ((mk (nnus-group-make-search-group
                            "rust-patches" "json_parse_buffer" '(4)))
                       (sgid (plist-get mk :gid)))
                  (should (integerp sgid))
                  (should (nnus-group--goto-gid sgid))
                  (let ((sbuf (nnus-summary-open
                               :group sgid :all t :sync t)))
                    (with-current-buffer sbuf
                      (should (= nnus-summary--total 2))
                      (should (equal nnus-summary--search-query
                                     "json_parse_buffer"))

                      ;; 5. `/ h' narrows by indexed headers; `/ w' pops.
                      (nnus-summary-limit-to-headers "from:alice")
                      (should (= nnus-summary--total 1))
                      (nnus-summary-pop-limit)
                      (should (= nnus-summary--total 2))

                      ;; 6. `C-u / h' excludes matching headers.
                      (nnus-summary-limit-to-headers "from:alice" t)
                      (should (= nnus-summary--total 1))
                      (nnus-summary-pop-limit)
                      (should (= nnus-summary--total 2))

                      ;; 7. `/ b' on unfetched headers reports unindexed.
                      (let ((err (should-error
                                  (nnus-summary-limit-to-bodies
                                   "nonexistent_body_token")
                                  :type 'user-error)))
                        (should (string-match-p
                                 "unindexed"
                                 (error-message-string err))))
                      (nnus-summary-exit))))))

            ;; 8. Server `G' opens server-scoped ephemeral search.
            (let ((srvbuf (nnus-group-enter-server-mode)))
              (with-current-buffer srvbuf
                (let ((found nil))
                  (dolist (row nnus-server--rows)
                    (when (equal (nnus-server--row-name row)
                                 "lab-nntp")
                      (setq found (nnus-server--row-sid row))))
                  (should found)
                  (should (nnus-server--goto-sid found))
                  (let ((sbuf (nnus-server-read-ephemeral-search-group
                               "from:alice")))
                    (should (nnus-test-wait-summary-open sbuf 5.0))
                    (with-current-buffer sbuf
                      (should (= nnus-summary--total 1))
                      (should (eq nnus-summary--return-to 'server))
                      (nnus-summary-exit)))))))
        (dolist (name '("*nnus-article*" "*nnus-summary*"
                        "*nnus-server*" "*nnus-group*"))
          (when-let* ((b (get-buffer name)))
            (when (buffer-live-p b)
              (kill-buffer b))))
        (nnus-ipc-close-connection)
        (nnus-test-stop-daemon daemon)
        (delete-directory dir t)))))

(provide 'nnus-search-tests)
;;; nnus-search-tests.el ends here
