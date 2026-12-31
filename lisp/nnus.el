;;; nnus.el --- Daemon-backed mail and news reader -*- lexical-binding: t; -*-

;; Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

;; Author: Bingshan Chang <chang@bingshan.org>
;; Maintainer: Bingshan Chang <chang@bingshan.org>
;; Version: 0.4.0
;; Package-Requires: ((emacs "30.1") (textui "0.9.0"))
;; Keywords: mail, news
;; URL: https://github.com/brsvh/emacs-nnus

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

;; Top-level entry point for nnus, a lightweight GNU Emacs mail and
;; news reader frontend backed by the external `nnusd' daemon.
;;
;; This library loads the subsystem modules (`nnus-group',
;; `nnus-group-core', `nnus-group-ops', `nnus-group-format',
;; `nnus-summary', `nnus-summary-core', `nnus-summary-viewport',
;; `nnus-summary-marks', `nnus-summary-ops', `nnus-summary-article',
;; `nnus-summary-refer', `nnus-summary-format', `nnus-article',
;; `nnus-article-view', `nnus-article-widgets', `nnus-article-wash',
;; `nnus-article-format', `nnus-article-html', `nnus-mime',
;; `nnus-server', `nnus-browse', `nnus-topic', `nnus-agent',
;; `nnus-category', `nnus-search', `nnus-ipc', `nnus-window',
;; `nnus-render', `nnus-render-glyphs', `nnus-faces', `nnus-util'),
;; registers the global `nnus-user-agent' mail user agent, and
;; provides `nnus', `nnus-check-env', `nnus-ping', and `nnus-version'.

;;; Code:

(require 'find-func)
(require 'json)
(require 'nnus-agent)
(require 'nnus-article)
(require 'nnus-browse)
(require 'nnus-category)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-render)
(require 'nnus-search)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-topic)
(require 'nnus-util)
(require 'package)
(require 'seq)
(require 'subr-x)

(defvar nnus--required-textui-functions
  '(textui-open
    textui-refresh-region
    textui-request-refresh
    textui-set-state)
  "Functions expected from `yibie/textui' when loaded.")

(defcustom nnus-ctl-program "nnusctl"
  "Name or file path of the `nnusctl' control executable.
Invoked by `nnus-check-env' to probe XDG paths, `tmpfs' staging
eligibility, `FS_NOCOMP_FL', SQLite, and GnuPG availability."
  :type 'string
  :group 'nnus)

(defcustom nnus-daemon-program "nnusd"
  "Name or file path of the `nnusd' daemon executable.
Started automatically when `nnus-ipc-auto-start' is non-nil and
the Unix domain socket is absent."
  :type 'string
  :group 'nnus)

(defun nnus--package-desc (package)
  "Return `package-desc' for PACKAGE from `package.el' or source."
  (or (package-get-descriptor package)
      (when-let* ((file
                   (ignore-errors
                     (find-library-name (symbol-name package)))))
        (with-temp-buffer
          (insert-file-contents file)
          (ignore-errors (package-buffer-info))))))

(defun nnus--required-version (package)
  "Return the minimum version string required for PACKAGE."
  (when-let* ((desc (nnus--package-desc 'nnus))
              (req (assq package (package-desc-reqs desc))))
    (package-version-join (cadr req))))

(defun nnus--library-version (library)
  "Return the installed version string for LIBRARY, or nil."
  (when-let* ((desc (nnus--package-desc library)))
    (package-version-join (package-desc-version desc))))

(defun nnus--check-textui ()
  "Probe `yibie/textui' availability, version, and required APIs."
  (let* ((loaded (and (require 'textui nil t) t))
         (required (nnus--required-version 'textui))
         (version (and loaded (nnus--library-version 'textui)))
         (missing
          (and loaded
               (seq-remove #'fboundp
                           nnus--required-textui-functions)))
         (version-ok
          (and loaded
               (or (null required)
                   (and version
                        (version<= required version))))))
    (list :available loaded
          :required required
          :version version
          :version-ok version-ok
          :missing missing
          :ok (and loaded (null missing) version-ok))))

(defun nnus--run-ctl-doctor (ctl-file)
  "Run CTL-FILE `doctor --json' and return parsed plist or nil."
  (when ctl-file
    (with-temp-buffer
      (let ((exit-code
             (call-process ctl-file nil (list t nil) nil
                           "doctor" "--json")))
        (when (eql exit-code 0)
          (goto-char (point-min))
          (ignore-errors
            (json-parse-buffer
             :object-type 'plist
             :null-object nil
             :false-object nil)))))))

(defun nnus-env-report ()
  "Return a plist describing the local nnus runtime environment."
  (let* ((min-emacs (nnus--required-version 'emacs))
         (emacs-ok
          (and min-emacs (version<= min-emacs emacs-version)))
         (native-json (fboundp 'json-parse-buffer))
         (textui (nnus--check-textui))
         (ctl-file (executable-find nnus-ctl-program))
         (doctor (nnus--run-ctl-doctor ctl-file))
         (ok (and emacs-ok native-json (plist-get textui :ok)
                  (and ctl-file doctor t))))
    (list :ok ok
          :emacs-version emacs-version
          :emacs-required min-emacs
          :emacs-ok emacs-ok
          :native-json native-json
          :textui textui
          :ctl-file ctl-file
          :doctor doctor)))

;;;###autoload
(defun nnus-check-env ()
  "Check local prerequisites for nnus and display a summary.
Returns the diagnostic plist produced by `nnus-env-report'."
  (interactive)
  (let* ((report (nnus-env-report))
         (textui (plist-get report :textui))
         (doctor (plist-get report :doctor))
         (runtime (and doctor (plist-get doctor :runtime)))
         (summary
          (format
           "nnus env: emacs=%s(%s) json=%s textui=%s(%s) ctl=%s stage=%s"
           (plist-get report :emacs-version)
           (if (plist-get report :emacs-ok) "ok" "too-old")
           (if (plist-get report :native-json) "ok" "missing")
           (or (plist-get textui :version)
               (if (plist-get textui :available) "loaded" "missing"))
           (if (plist-get textui :ok) "ok" "incomplete")
           (if (plist-get report :ctl-file) "ok" "missing")
           (if (and runtime (plist-get runtime :stage_enabled))
               "tmpfs"
             "inband"))))
    (message "%s" summary)
    report))

;;;###autoload
(defun nnus-ping (&optional bytes)
  "Connect to `nnusd', complete `hello', and display daemon status.
With optional numeric prefix argument BYTES, echo a payload of that
many bytes."
  (interactive "P")
  (let* ((count (if bytes (prefix-numeric-value bytes) 0))
         (report (nnus-ipc-ping nil count)))
    (message
     "nnus ping: server=%s proto=%d stage=%s mode=%s bytes=%d rtt=%.2fms"
     (plist-get report :server)
     (plist-get report :proto)
     (if (plist-get report :stage-enabled) "tmpfs" "inband")
     (plist-get report :mode)
     (plist-get report :bytes)
     (plist-get report :rtt-ms))
    report))

;;;###autoload
(defun nnus (&optional arg)
  "Start the nnus mail and news reader and open `*nnus-group*'.
With prefix argument ARG, list all subscribed groups including
those with zero unread articles."
  (interactive "P")
  (nnus-group-open arg))

;;;###autoload
(defun nnus-compose-mail
    (&optional
     _to
     _subject
     _other-headers
     _continue
     _switch-function
     _yank-action
     _send-actions
     _return-action)
  "Compose a new message with nnus."
  (interactive)
  (user-error "Message composition is not yet implemented"))

;;;###autoload
(define-mail-user-agent
  'nnus-user-agent #'nnus-compose-mail #'ignore #'ignore nil)

(provide 'nnus)
;;; nnus.el ends here
