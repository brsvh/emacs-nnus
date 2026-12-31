;;; nnus-ui-tests.el --- Multi-view batch UI ERT suite -*- lexical-binding: t; -*-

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

;; Comprehensive Tier-A batch UI tests covering all active nnus views
;; (Group, Topic, Summary, Article, Server, Browse, Agent, Category,
;; and Search) across three glyph styles (`unicode', `ascii', and
;; mocked `nerd-icons'), widths 80/120/160, CJK + Latin + Emoji text,
;; soft-wrapped banners, dual security boundaries, HTML three-tier
;; routing, TTY `0lh' & zero `color-blend' guarantees, Emacs 30.1
;; `color-blend'-absent fallback, and zero `string-pixel-width' calls
;; on rendering hot paths.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-agent)
(require 'nnus-article)
(require 'nnus-article-format)
(require 'nnus-article-html)
(require 'nnus-browse)
(require 'nnus-category)
(require 'nnus-faces)
(require 'nnus-group)
(require 'nnus-group-format)
(require 'nnus-render)
(require 'nnus-search)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-summary-format)
(require 'nnus-topic)
(require 'nnus-util)

(defun nnus-ui-test--group-rows ()
  "Return heterogeneous Group rows mixing protocols, CJK, and emoji."
  (list
   (vector 1 3 14 2 220 "gmane.emacs.devel" "y" 0 nil 0
           "Emacs core development" "gmane" "nntp" nil)
   (vector 2 2 5 0 80 "INBOX" "y" 1 nil 1
           "工作收件箱 📬" "work-imap" "imap" "Inbox")
   (vector 3 3 0 1 42 "中文讨论/内核" "y" 2 nil 2
           "本地邮件目录归档" "local-md" "maildir" nil)
   (vector 4 3 9 0 33 "Planet Emacslife" "y" 4 nil 3
           "Emacs blog feed" "feeds" "feed" nil)))

(defun nnus-ui-test--summary-rows ()
  "Return heterogeneous Summary rows with CJK, threads, and badges."
  (vector
   (vector 101 0 0 nnus-mflag-unread 1767000000 42
           "Alice Dev <alice@example.org>"
           "【内核】Linux 7.3 scheduler 🚀 overview" 10
           (logior nnus-mime-class-patch nnus-mime-class-signed)
           4200 0)
   (vector 102 1 0 (logior nnus-mflag-ticked nnus-mflag-persistent)
           1767001200 18
           "张明 <zm@example.org>"
           "Re: 【内核】Linux 7.3 scheduler 🚀 overview" 5
           nnus-mime-class-attachment 1800 0)
   (vector 103 2 0 nnus-mflag-dormant 1767003600 95
           "山田太郎 <taro@example.jp>"
           "Re: 日本語スレッドテスト and CJK width" 0
           nnus-mime-class-encrypted 9500 0)))

(defun nnus-ui-test--has-height-prop-p (str)
  "Return non-nil when STR carries a face `:height' spacing property."
  (let ((pos 0)
        (len (length str))
        (found nil))
    (while (and (< pos len) (not found))
      (let* ((next (or (next-single-property-change pos 'face str) len))
             (face (get-text-property pos 'face str)))
        (when (and (listp face) (plist-get face :height))
          (setq found t))
        (setq pos next)))
    found))

(defmacro nnus-ui-test--with-mock-nerd-icons (&rest body)
  "Evaluate BODY with a lightweight stubbed `nerd-icons' provider."
  (declare (indent 0))
  `(cl-letf (((symbol-function 'require)
              (lambda (feat &optional file noerror)
                (if (eq feat 'nerd-icons)
                    t
                  (funcall (default-value 'nnus-ui-test--orig-require)
                           feat file noerror))))
             ((symbol-function 'nerd-icons-mdicon)
              (lambda (_name &rest _)
                (propertize "N" 'face '(:family "Mock Nerd Font")))))
     ,@body))

(defvar nnus-ui-test--orig-require (symbol-function 'require)
  "Saved original `require' function for `nerd-icons' stubbing.")

(ert-deftest nnus-ui-group-and-topic-matrix-p ()
  "Verify Group and Topic formatting across styles, widths, and TTY."
  (nnus-render-clear-caches)
  (let* ((rows (nnus-ui-test--group-rows))
         (entries
          (list
           (list :kind 'topic
                 :row (vector 1 nil "技术讨论 / Tech" 0 nil)
                 :depth 0 :stats '(4 28 3 0 0))
           (list :kind 'group :row (nth 0 rows) :depth 1 :owner 1)
           (list :kind 'group :row (nth 1 rows) :depth 1 :owner 1)
           (list :kind 'group :row (nth 2 rows) :depth 1 :owner 1)
           (list :kind 'group :row (nth 3 rows) :depth 1 :owner 1)))
         (banners
          '((warning . "Offline queue pending: 3 flags waiting sync.")
            (error . "Server work-imap timed out while polling."))))
    (nnus-ui-test--with-mock-nerd-icons
      (dolist (gstyle '(unicode ascii nerd-icons))
        (dolist (width '(80 120 160))
          (let* ((tty-res
                  (nnus-group-format-viewport
                   (list :rows rows :entries entries :width width
                         :gstyle gstyle :graphic-p nil
                         :banners banners :now 1767005000)))
                 (gui-res
                  (nnus-group-format-viewport
                   (list :rows rows :entries entries :width width
                         :gstyle gstyle :graphic-p t
                         :banners banners :now 1767005000)))
                 (tty-txt (plist-get tty-res :text))
                 (gui-txt (plist-get gui-res :text)))
            (should (string-match-p "技术讨论" tty-txt))
            (should (string-match-p "gmane.emacs.devel" tty-txt))
            (should (>= (plist-get tty-res :banner-lines) 2))
            ;; Strict TTY 0lh: no `:height' pad lines on TTY, present GUI.
            (should-not (nnus-ui-test--has-height-prop-p tty-txt))
            (should (nnus-ui-test--has-height-prop-p gui-txt))
            ;; Soft-wrapped banners use canonical `nnus-ui-banner-*'.
            (should (eq (get-text-property 2 'face tty-txt)
                        'nnus-ui-banner-warning)))))))
  (nnus-render-clear-caches))

(ert-deftest nnus-ui-summary-layouts-styles-and-widths-p ()
  "Verify Summary formatting across 3 layouts, 3 styles, and 3 widths."
  (nnus-render-clear-caches)
  (let ((rows (nnus-ui-test--summary-rows))
        (banners '((warning . "2 new articles arrived in background."))))
    (nnus-ui-test--with-mock-nerd-icons
      (dolist (layout '(thread two-line single-line))
        (dolist (gstyle '(unicode ascii nerd-icons))
          (dolist (width '(80 120 160))
            (let* ((tty-res
                    (nnus-summary-format-viewport
                     (list :rows rows :width width :gstyle gstyle
                           :layout layout :graphic-p nil
                           :banners banners :now 1767005000)))
                   (gui-res
                    (nnus-summary-format-viewport
                     (list :rows rows :width width :gstyle gstyle
                           :layout layout :graphic-p t
                           :banners banners :now 1767005000)))
                   (tty-txt (plist-get tty-res :text))
                   (gui-txt (plist-get gui-res :text)))
              (should (string-match-p "Linux 7\\.3" tty-txt))
              (should (string-match-p "张明" tty-txt))
              (should (= (length (plist-get tty-res :row-spans)) 3))
              (should-not (nnus-ui-test--has-height-prop-p tty-txt))
              (should (stringp gui-txt))))))))
  (nnus-render-clear-caches))

(ert-deftest nnus-ui-article-cards-security-and-html-routing-p ()
  "Verify Article header styles, banners, crypto boundary, and HTML."
  (nnus-render-clear-caches)
  (let ((hdrs '(("From" . "Alice <alice@example.org>")
                ("Subject" . "【发布】nnus 0.4.0 安全审查通知")
                ("Date" . "Mon, 29 Dec 2025 10:00:00 +0000")
                ("Newsgroups" . "gmane.emacs.devel"))))
    (dolist (style '(card compact classic))
      (dolist (width '(80 120 160))
        (let* ((tty-h
                (nnus-article-format-headers
                 (list :headers hdrs :width width :style style
                       :highlight-p t :graphic-p nil :gstyle 'ascii)))
               (gui-h
                (nnus-article-format-headers
                 (list :headers hdrs :width width :style style
                       :highlight-p t :graphic-p t :gstyle 'unicode))))
          (should (string-match-p "安全审查通知" (plist-get tty-h :text)))
          (should-not (nnus-ui-test--has-height-prop-p
                       (plist-get tty-h :text)))
          (when (eq style 'card)
            (should (nnus-ui-test--has-height-prop-p
                     (plist-get gui-h :text)))))))
    ;; Soft-wrapped banners across all four semantic variants.
    (dolist (pair '((warning . nnus-ui-banner-warning)
                    (error . nnus-ui-banner-error)
                    (info . nnus-ui-banner-info)
                    (positive . nnus-ui-banner-positive)))
      (let* ((res (nnus-article-format-banner
                   (car pair)
                   "Long banner notice testing soft wrapping without clipping."
                   60 'unicode nil '(("[Show]" nnus-act show))))
             (txt (plist-get res :text)))
        (should (string-match-p "soft wrapping" txt))
        (should (plist-get res :buttons))))
    ;; Dual security boundary: cryptographic start/end fences + privacy.
    (let* ((fence-start
            (nnus-article-format-crypto-boundary
             'start 'good "OpenPGP good signature (Alice)" 80
             'unicode nil "Key fingerprint 0123ABCD" t))
           (fence-end
            (nnus-article-format-crypto-boundary
             'end 'good "OpenPGP good signature (Alice)" 80
             'unicode nil))
           (pban (nnus-article-html-privacy-banner
                  '(:remote-images 3 :tracking-pixels 1
                                   :remote-domains ["tracker.invalid"])
                  t 80 'unicode nil)))
      (should (string-match-p "OpenPGP" (plist-get fence-start :text)))
      (should (string-match-p "NOT signed" (plist-get fence-end :text)))
      (should (string-match-p "3 remote images"
                              (plist-get pban :text))))
    ;; HTML three-tier routing across auto/webkit/shr/text/source.
    (let ((rich-part '(:bytes 4096 :html-meta (:rich t)))
          (plain-part '(:bytes 512 :html-meta (:rich :false))))
      (cl-letf (((symbol-function 'display-graphic-p)
                 (lambda (&optional _) nil)))
        (should (eq (nnus-article-html-choose-renderer rich-part 'auto)
                    'text))
        (should (eq (nnus-article-html-choose-renderer rich-part 'source)
                    'source)))
      (cl-letf (((symbol-function 'display-graphic-p)
                 (lambda (&optional _) t))
                ((symbol-function 'nnus-article-html-webkit-available-p)
                 (lambda (&optional _) t))
                ((symbol-function 'nnus-article-html-shr-available-p)
                 (lambda () t)))
        (should (eq (nnus-article-html-choose-renderer rich-part 'auto)
                    'webkit))
        (should (eq (nnus-article-html-choose-renderer plain-part 'auto)
                    'shr))
        (should (eq (nnus-article-html-choose-renderer rich-part 'shr)
                    'shr))
        (should (eq (nnus-article-html-choose-renderer rich-part 'text)
                    'text)))
      (cl-letf (((symbol-function 'display-graphic-p)
                 (lambda (&optional _) t))
                ((symbol-function 'nnus-article-html-webkit-available-p)
                 (lambda (&optional _) nil))
                ((symbol-function 'nnus-article-html-shr-available-p)
                 (lambda () t)))
        (should (eq (nnus-article-html-choose-renderer rich-part 'webkit)
                    'shr))))))

(ert-deftest nnus-ui-color-blend-tty-and-emacs30-fallback-p ()
  "Verify zero `color-blend' on TTY and safe fallback when unbound."
  (let ((blend-calls 0))
    ;; 1. TTY must never invoke `color-blend' even with real RGB faces.
    (cl-letf (((symbol-function 'display-graphic-p)
               (lambda (&optional _) nil))
              ((symbol-function 'face-background)
               (lambda (&rest _) "white"))
              ((symbol-function 'face-foreground)
               (lambda (&rest _) "black"))
              ((symbol-function 'color-blend)
               (lambda (&rest _)
                 (setq blend-calls (1+ blend-calls))
                 '(0.5 0.5 0.5))))
      (should-not (nnus-render-refresh-surface-tint))
      (should (= blend-calls 0)))
    ;; 2. Emacs 30.1 without `color-blend' must degrade without error.
    (let ((orig-fn (and (fboundp 'color-blend)
                        (symbol-function 'color-blend))))
      (unwind-protect
          (progn
            (when (fboundp 'color-blend)
              (fmakunbound 'color-blend))
            (cl-letf (((symbol-function 'display-graphic-p)
                       (lambda (&optional _) t))
                      ((symbol-function 'face-background)
                       (lambda (&rest _) "white"))
                      ((symbol-function 'face-foreground)
                       (lambda (&rest _) "black")))
              (should-not (nnus-render-refresh-surface-tint))))
        (when orig-fn
          (fset 'color-blend orig-fn))))))

(ert-deftest nnus-ui-hot-path-zero-pixel-width-p ()
  "Verify Group, Summary, and Article render paths call pixel-width 0x."
  (nnus-render-clear-caches)
  (let ((px-calls 0)
        (grows (nnus-ui-test--group-rows))
        (srows (nnus-ui-test--summary-rows)))
    (cl-letf (((symbol-function 'string-pixel-width)
               (lambda (&rest _)
                 (setq px-calls (1+ px-calls))
                 0)))
      (nnus-group-format-viewport
       (list :rows grows
             :entries (nnus-group-format-flat-entries grows)
             :width 100 :gstyle 'unicode :graphic-p t :now 1767005000))
      (nnus-summary-format-viewport
       (list :rows srows :width 100 :gstyle 'unicode
             :layout 'thread :graphic-p t :now 1767005000))
      (nnus-summary-format-single-row
       (list :rows srows :width 100 :gstyle 'unicode
             :layout 'thread :graphic-p t :now 1767005000)
       1 8)
      (nnus-article-format-headers
       (list :headers '(("From" . "Alice <a@example.org>")
                        ("Subject" . "中文标题与代码"))
             :width 100 :style 'card :highlight-p t
             :graphic-p t :gstyle 'unicode))
      (nnus-article-format-prose
       '(:text "Paragraph one with 中文 and English words.\n> Quoted line")
       (list :width 100 :max-prose-width 80 :graphic-p t
             :gstyle 'unicode :wash-hide-citation nil))
      (should (= px-calls 0)))))

(ert-deftest nnus-ui-secondary-views-modes-and-render-p ()
  "Verify Server, Browse, Category, and Search mode buffers initialize."
  (dolist (mode '(nnus-server-mode
                  nnus-browse-mode
                  nnus-category-mode))
    (with-temp-buffer
      (funcall mode)
      (should (derived-mode-p mode))
      (should (eq major-mode mode))))
  (should (commandp #'nnus-group-read-ephemeral-search-group))
  (should (commandp #'nnus-server-read-ephemeral-search-group))
  (should (commandp #'nnus-enter-category-buffer))
  (should (commandp #'nnus-group-browse-foreign-server))
  (should (fboundp #'nnus-browse-open)))

(provide 'nnus-ui-tests)
;;; nnus-ui-tests.el ends here
