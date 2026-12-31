;;; nnus-util.el --- Shared utilities and constants for nnus -*- lexical-binding: t; -*-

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

;; Shared customization group hierarchy (`M-x customize-group RET
;; nnus'), wire-level article mark and thread flag bitmasks matching
;; `nnus-thread' and `nnusd', and common user commands (`nnus-bug',
;; `nnus-info-find-node').  This module has zero `nnus-*'
;; dependencies so every higher layer can require it without cycles.

;;; Code:

;;;; Customization Groups

(defgroup nnus nil
  "Modern daemon-backed mail and news reader."
  :group 'applications
  :prefix "nnus-")

(defgroup nnus-ipc nil
  "Unix socket IPC settings for communicating with `nnusd'."
  :group 'nnus
  :prefix "nnus-ipc-")

(defgroup nnus-window nil
  "Role-based window layout and refresh settings for nnus."
  :group 'nnus
  :prefix "nnus-window-")

(defgroup nnus-faces nil
  "Faces used by nnus buffers."
  :group 'nnus
  :group 'faces
  :prefix "nnus-")

(defgroup nnus-ui nil
  "Modern layout, glyphs, and header-line settings for nnus."
  :group 'nnus
  :prefix "nnus-ui-")

(defgroup nnus-group nil
  "Group and Topic buffer settings for nnus."
  :group 'nnus
  :prefix "nnus-group-")

(defgroup nnus-server nil
  "Server and Browse buffer settings for nnus."
  :group 'nnus
  :prefix "nnus-server-")

(defgroup nnus-summary nil
  "Summary buffer threading, marks, and navigation settings."
  :group 'nnus
  :prefix "nnus-summary-")

(defgroup nnus-article nil
  "Article buffer display and washing settings for nnus."
  :group 'nnus
  :prefix "nnus-article-")

(defgroup nnus-mime nil
  "MIME part display, button, and saving settings for nnus."
  :group 'nnus
  :prefix "nnus-mime-")

(defgroup nnus-agent nil
  "Offline Agent policy, persistence, and expiry settings."
  :group 'nnus
  :prefix "nnus-")

(defgroup nnus-search nil
  "Full-text search and saved search group settings for nnus."
  :group 'nnus
  :prefix "nnus-search-")

;;;; Shared User Options

(defcustom nnus-expert-user nil
  "When non-nil, skip confirmation prompts for destructive actions.
Affects group catch-up, Agent category deletion, and similar
high-impact commands where Gnus honors `gnus-expert-user'."
  :type 'boolean
  :group 'nnus)

(defvar nnus-plugged t
  "Non-nil when nnus is plugged (online) and allowed to use network.")

(defvar nnus-after-sync-functions nil
  "Abnormal hook run after a daemon background sync job finishes.
Each function is called with `(SERVER PAYLOAD)' where SERVER is the
server name string (or nil for multi-server syncs) and PAYLOAD is
the decoded daemon event plist.")

(defvar nnus-before-exit-hook nil
  "Normal hook run immediately before exiting an nnus session.")

(defvar nnus-summary-active-group-functions nil
  "Abnormal hook run when `*nnus-summary*' opens, switches, or closes.
Each function is called with `(GID)' where GID is the integer group
ID currently displayed in Summary, or nil when Summary closes.")

;;;; Wire Mark & Thread Flag Constants

(defconst nnus-mflag-unread (ash 1 0)
  "Article mark bit: unread.")

(defconst nnus-mflag-ticked (ash 1 1)
  "Article mark bit: ticked (`!').")

(defconst nnus-mflag-dormant (ash 1 2)
  "Article mark bit: dormant (`?').")

(defconst nnus-mflag-sparse (ash 1 3)
  "Article mark bit: sparse placeholder (`Q').")

(defconst nnus-mflag-persistent (ash 1 4)
  "Article mark bit: persistent (`*').")

(defconst nnus-mflag-expirable (ash 1 5)
  "Article mark bit: expirable (`E').")

(defconst nnus-mflag-replied (ash 1 6)
  "Article mark bit: replied (`A').")

(defconst nnus-mflag-forwarded (ash 1 7)
  "Article mark bit: forwarded (`F').")

(defconst nnus-mflag-saved (ash 1 8)
  "Article mark bit: saved (`S').")

(defconst nnus-mflag-unseen (ash 1 9)
  "Article mark bit: unseen in current session (`.').")

(defconst nnus-mflag-processable (ash 1 10)
  "Article mark bit: process-marked (`#').")

(defconst nnus-mflag-killed (ash 1 11)
  "Article mark bit: killed (`K').")

(defconst nnus-mflag-downloadable (ash 1 12)
  "Article mark bit: marked for offline download (`%').")

(defconst nnus-mflag-fetched (ash 1 13)
  "Article mark bit: full body cached locally.")

(defconst nnus-tflag-subject-fallback (ash 1 0)
  "Thread flag bit: parent linked via bounded subject fallback.")

(defconst nnus-tflag-cycle-broken (ash 1 1)
  "Thread flag bit: cyclic reference dropped to preserve tree order.")

(defconst nnus-tflag-refs-inconsistent (ash 1 2)
  "Thread flag bit: References prefix disagreed with parent chain.")

(defconst nnus-tflag-refs-malformed (ash 1 3)
  "Thread flag bit: raw References header contained malformed tokens.")

(defconst nnus-tflag-provisional-parent (ash 1 4)
  "Thread flag bit: provisional parent inferred on sparse node.")

(defconst nnus-tflag-last-child (ash 1 8)
  "Thread flag bit: last sibling under its parent.")

(defconst nnus-tflag-has-children (ash 1 9)
  "Thread flag bit: node has child articles.")

(defconst nnus-tflag-collapsed (ash 1 10)
  "Thread flag bit: subthread is folded.")

;;;; Wire `article.xflags' and Derived View Flag Constants

(defconst nnus-xflag-remote-absent (ash 1 0)
  "Extended flag bit: remote server reported article absent (430).")

(defconst nnus-xflag-server-gone (ash 1 1)
  "Extended flag bit: article fell below server active low watermark.")

(defconst nnus-xflag-forgotten (ash 1 2)
  "Extended flag bit: header metadata expired or forgotten.")

(defconst nnus-xflag-has-revisions (ash 1 3)
  "Extended flag bit: feed article has stored upstream revisions.")

(defconst nnus-xflag-sync-pending (ash 1 8)
  "Derived view flag bit: article has pending write-back operations.")

(defconst nnus-xflag-sync-failed (ash 1 9)
  "Derived view flag bit: article has failed or conflicted write-back.")

(defconst nnus-xflag-subject-changed (ash 1 10)
  "Derived view flag bit: subject differs from visible parent row.")

;;;; Wire `article.mime_class' Bitmask Constants

(defconst nnus-mime-class-multipart (ash 1 0)
  "MIME classification bit: `multipart/*' container present.")

(defconst nnus-mime-class-html (ash 1 1)
  "MIME classification bit: `text/html' part present.")

(defconst nnus-mime-class-attachment (ash 1 2)
  "MIME classification bit: non-inline attachment present.")

(defconst nnus-mime-class-signed (ash 1 3)
  "MIME classification bit: signed message or inline PGP signature.")

(defconst nnus-mime-class-encrypted (ash 1 4)
  "MIME classification bit: encrypted message or inline PGP block.")

(defconst nnus-mime-class-patch (ash 1 5)
  "MIME classification bit: unified or git diff patch detected.")

(defconst nnus-mime-class-non-utf8 (ash 1 6)
  "MIME classification bit: non-UTF-8 charset or raw 8-bit bytes.")

(defconst nnus-mime-class-binary (ash 1 7)
  "MIME classification bit: inline binary encoding (yEnc/uuencode).")

;;;; Custom Option Validators

(defun nnus-util-set-integer-range (sym val min-val &optional max-val)
  "Validate integer VAL for option SYM within MIN-VAL..MAX-VAL.
When MAX-VAL is nil, only the lower bound MIN-VAL is enforced."
  (unless (and (integerp val)
               (>= val min-val)
               (or (null max-val) (<= val max-val)))
    (user-error
     (if max-val
         "%s must be an integer between %d and %d (got %S)"
       "%s must be an integer >= %d (got %S)")
     sym min-val (or max-val val) val))
  (set-default sym val))

(defun nnus-util-set-number-min (sym val min-val &optional exclusive)
  "Validate number VAL for option SYM against lower bound MIN-VAL.
When EXCLUSIVE is non-nil, VAL must be strictly greater than MIN-VAL."
  (unless (and (numberp val)
               (if exclusive (> val min-val) (>= val min-val)))
    (user-error "%s must be a number %s %s (got %S)"
                sym (if exclusive ">" ">=") min-val val))
  (set-default sym val))

(defun nnus-util-set-number-range (sym val min-val max-val)
  "Validate number VAL for option SYM within MIN-VAL..MAX-VAL."
  (unless (and (numberp val) (>= val min-val) (<= val max-val))
    (user-error "%s must be a number between %s and %s (got %S)"
                sym min-val max-val val))
  (set-default sym val))

(defun nnus-util-set-address-matcher (sym val)
  "Validate VAL for SYM as nil, a regexp string, or list of strings."
  (unless (or (null val)
              (stringp val)
              (and (listp val)
                   (not (null val))
                   (let ((ok t))
                     (dolist (item val ok)
                       (unless (stringp item)
                         (setq ok nil))))))
    (user-error
     "%s must be nil, a regexp string, or a list of strings (got %S)"
     sym val))
  (set-default sym val))

(defun nnus-util-set-choice (sym val choices)
  "Validate option SYM value VAL against allowed symbol list CHOICES."
  (unless (memq val choices)
    (user-error "%s must be one of %S (got %S)" sym choices val))
  (set-default sym val))

(defun nnus-util-set-optional-integer-min
    (sym val min-val &optional allow-t)
  "Validate VAL for SYM as nil, optional t, or integer >= MIN-VAL.
When ALLOW-T is non-nil, symbol t is also accepted."
  (unless (or (null val)
              (and allow-t (eq val t))
              (and (integerp val) (>= val min-val)))
    (user-error "%s must be %s or an integer >= %d (got %S)"
                sym
                (if allow-t "nil, t," "nil")
                min-val val))
  (set-default sym val))

;;;; Shared Commands

(defconst nnus-version "0.4.0"
  "Version string of the nnus Emacs frontend.")

;;;###autoload
(defun nnus-version ()
  "Display the nnus version string in the echo area."
  (interactive)
  (message "nnus %s" nnus-version))

;;;###autoload
(defun nnus-info-find-node ()
  "Open the nnus Texinfo manual in Info."
  (interactive)
  (info "(nnus)"))

;;;###autoload
(defun nnus-bug ()
  "Display instructions for reporting a bug in nnus."
  (interactive)
  (message
   "Report nnus %s issues at https://github.com/brsvh/emacs-nnus"
   nnus-version))

(provide 'nnus-util)
;;; nnus-util.el ends here
