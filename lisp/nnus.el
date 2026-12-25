;;; nnus.el --- Daemon-backed mail and news reader -*- lexical-binding: t; -*-

;; Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>

;; Author: Bingshan Chang <chang@bingshan.org>
;; Maintainer: Bingshan Chang <chang@bingshan.org>
;; Version: 0.1.0
;; Package-Requires: ((emacs "30.1"))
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

;; Entrypoint for nnus, a lightweight GNU Emacs frontend backed by the
;; external `nnusd' daemon.

;;; Code:

(defgroup nnus nil
  "Modern daemon-backed mail and news reader."
  :group 'applications
  :prefix "nnus-")

(defconst nnus-version "0.1.0"
  "Version string of the nnus Emacs frontend.")

;;;###autoload
(defun nnus ()
  "Start the nnus mail and news reader."
  (interactive)
  (message "nnus %s initialized" nnus-version))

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
