;;; nnus-search.el --- Full-text search and saved search groups for nnus -*- lexical-binding: t; -*-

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

;; Full-text Tantivy search commands across Group (`G G', `G g'),
;; Server (`G'), and Summary (`/ b', `/ h', `C-c C-p', `A W').
;;
;; All queries execute locally against `nnusd' via `search.query' and
;; `search.save' without downloading uncached bodies; persisted search
;; groups live under the built-in `local' server and support warping
;; back to the origin group (`A W') and cross-group mark routing.

;;; Code:

(require 'cl-lib)
(require 'nnus-group)
(require 'nnus-ipc)
(require 'nnus-server)
(require 'nnus-summary)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)

(declare-function nnus-topic-tid-at-point "nnus-topic" ())
(declare-function nnus-topic-subtree-gids "nnus-topic"
                  (tid &optional displayed-only))

;;;; Group search commands (`G G', `G g')

(defun nnus-search--group-scope-at-point (&optional arg)
  "Resolve `(SCOPE . MARKED-GIDS)' for Group search commands with ARG.
Prefix ARG searches all groups.  Otherwise uses `#' process-marked
groups, the topic subtree when point is on a topic heading, the group
at point, or all groups if none applies."
  (let ((marked (nnus-group-marked-gids)))
    (cond
     (arg (cons "all" nil))
     (marked (cons (list :groups (vconcat marked)) marked))
     ((and (bound-and-true-p nnus-topic-mode)
           (fboundp 'nnus-topic-tid-at-point)
           (nnus-topic-tid-at-point))
      (let ((sub (nnus-topic-subtree-gids
                  (nnus-topic-tid-at-point))))
        (if sub
            (cons (list :groups (vconcat sub)) nil)
          (cons "all" nil))))
     ((nnus-group-gid-at-point)
      (cons (list :groups (vector (nnus-group-gid-at-point))) nil))
     (t (cons "all" nil)))))

;;;###autoload
(defun nnus-group-read-ephemeral-search-group (query &optional arg)
  "Open an ephemeral search Summary buffer matching QUERY (`G G').
By default scopes to `#` process-marked groups, the current topic
subtree, or the group at point.  With prefix argument ARG (`C-u'),
search across all groups."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Search all groups: "
            "Search query: "))
         current-prefix-arg))
  (let* ((resolved (nnus-search--group-scope-at-point arg))
         (scope (car resolved))
         (marked (cdr resolved)))
    (when marked
      (nnus-group-clear-process-marks marked)
      (when (derived-mode-p 'textui-mode)
        (textui-refresh (current-buffer))))
    (nnus-summary-open-search query
                              :scope scope
                              :return-to 'group)))

;;;###autoload
(defun nnus-group-make-search-group (name query &optional arg)
  "Create a persistent search group NAME for QUERY (`G g').
Scope follows process marks, topic subtree, group at point, or all
groups when prefix argument ARG (`C-u') is non-nil."
  (interactive
   (list (read-string "Search group name: ")
         (read-string
          (if current-prefix-arg
              "Search all groups query: "
            "Search query: "))
         current-prefix-arg))
  (let ((trimmed-name (string-trim (or name "")))
        (trimmed-query (string-trim (or query ""))))
    (when (string-empty-p trimmed-name)
      (user-error "Search group name must not be empty"))
    (when (string-empty-p trimmed-query)
      (user-error "Search query must not be empty"))
    (let* ((resolved (nnus-search--group-scope-at-point arg))
           (scope (car resolved))
           (marked (cdr resolved))
           (res (car (nnus-ipc-call
                      "search.save"
                      (list :name trimmed-name
                            :q trimmed-query
                            :scope scope))))
           (gid (plist-get res :group_id)))
      (when marked
        (nnus-group-clear-process-marks marked))
      (nnus-group-reload gid)
      (message "Created search group %s (gid %d)" trimmed-name gid)
      res)))

;;;; Server search command (`G')

;;;###autoload
(defun nnus-server-read-ephemeral-search-group (query)
  "Search all groups on the server at point for QUERY (`G')."
  (interactive
   (let ((info (nnus-server-current-info)))
     (list (read-string (format "Search %s: " (cdr info))))))
  (let* ((info (nnus-server-current-info))
         (sid (car info))
         (sname (cdr info)))
    (nnus-summary-open-search
     query
     :scope (list :server sid)
     :return-to 'server
     :title (format "search[%s]: %s" sname (string-trim query)))))

;;;; Summary search commands (`/ b', `/ h', `C-c C-p', `A W')

;;;###autoload
(defun nnus-summary-limit-to-bodies (query &optional not-matching)
  "Limit `*nnus-summary*' to articles whose indexed bodies match QUERY.
Powered by the local Tantivy body-tier index without downloading
unfetched articles; reports unindexed body counts when partial.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude body (query): "
            "Limit to body (query): "))
         current-prefix-arg))
  (let ((trimmed (string-trim (or query ""))))
    (unless (string-empty-p trimmed)
      (plist-get
       (nnus-summary-limit-push
        "body"
        :pattern trimmed
        :exclude (if not-matching t :false))
       :removed))))

;;;###autoload
(defun nnus-summary-limit-to-headers (query &optional not-matching)
  "Limit `*nnus-summary*' to articles whose indexed headers match QUERY.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude headers (query): "
            "Limit to headers (query): "))
         current-prefix-arg))
  (let ((trimmed (string-trim (or query ""))))
    (unless (string-empty-p trimmed)
      (plist-get
       (nnus-summary-limit-push
        "headers"
        :pattern trimmed
        :exclude (if not-matching t :false))
       :removed))))

;;;###autoload
(defun nnus-summary-make-group-from-search (name)
  "Persist the active search view as a permanent search group NAME.
Signals `user-error' when the current Summary buffer is not a search
view."
  (interactive
   (let* ((info (nnus-summary-search-info))
          (query (plist-get info :query))
          (gname (plist-get info :group-name)))
     (unless (and (stringp query) (not (string-empty-p query)))
       (user-error "%s is not a search group" gname))
     (list (read-string "Search group name: "))))
  (let* ((info (nnus-summary-search-info))
         (query (plist-get info :query))
         (scope (or (plist-get info :scope) "all"))
         (gname (plist-get info :group-name)))
    (unless (and (stringp query) (not (string-empty-p query)))
      (user-error "%s is not a search group" gname))
    (let ((trimmed (string-trim (or name ""))))
      (when (string-empty-p trimmed)
        (user-error "Search group name must not be empty"))
      (let* ((res (car (nnus-ipc-call
                        "search.save"
                        (list :name trimmed
                              :q query
                              :scope scope))))
             (gid (plist-get res :group_id)))
        (when-let* ((gbuf (get-buffer "*nnus-group*")))
          (when (buffer-live-p gbuf)
            (with-current-buffer gbuf
              (ignore-errors (nnus-group-reload)))))
        (message "Saved search group %s (gid %d)" trimmed gid)
        res))))

;;;###autoload
(defun nnus-warp-to-article ()
  "Jump from a search Summary hit to its origin group (`A W')."
  (interactive)
  (let ((orig (nnus-summary-origin-at-point)))
    (unless orig
      (user-error "No origin group for current article"))
    (let ((aid (nth 0 orig))
          (origin-gid (nth 1 orig))
          (origin-name (nth 2 orig))
          (origin-num (nth 3 orig)))
      (nnus-summary-open :group origin-gid
                         :all t
                         :anchor-aid aid
                         :return-to 'group)
      (message "Warped to %s (article %d)" origin-name origin-num))))

(provide 'nnus-search)
;;; nnus-search.el ends here
