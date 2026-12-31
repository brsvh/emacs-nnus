;;; nnus-summary-ops.el --- Summary limits, threads, sort, and backend ops -*- lexical-binding: t; -*-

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

;; Summary view transformations and article lifecycle operations for
;; `*nnus-summary*': saving/piping/MIME extraction (`O *', `X m',
;; `K *'), stackable limiting (`/' and `x'), thread folding/navigation/
;; rethreading (`T *'), sorting (`C-c C-s *'), persistence (`*'),
;; Agent controls (`J *'), expiry (`B e'), and writable backend mail
;; operations (`B m', `B c', `B DEL', `B i', `B I', `B r').
;;
;; Depends on `nnus-summary-core' without importing `nnus-summary' or
;; `nnus-summary-marks' (strict acyclic Summary module DAG).

;;; Code:

(require 'cl-lib)
(require 'mail-extr)
(require 'nnus-article)
(require 'nnus-ipc)
(require 'nnus-mime)
(require 'nnus-summary-core)
(require 'nnus-summary-viewport)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'time-date)

(defcustom nnus-summary-default-saver #'nnus-summary-save-article-mail
  "Default article saver function called by `o' and `O o'.
Defaults to `nnus-summary-save-article-mail' (Unix mbox format)."
  :type '(choice (function-item :tag "Unix mbox file"
                                nnus-summary-save-article-mail)
                 (function-item :tag "Append raw RFC 5322 file"
                                nnus-summary-save-article-file)
                 (function-item :tag "Overwrite raw RFC 5322 file"
                                nnus-summary-write-article-file)
                 (function-item :tag "Append body file"
                                nnus-summary-save-article-body-file)
                 (function-item :tag "Overwrite body file"
                                nnus-summary-write-article-body-file)
                 function)
  :group 'nnus-summary)


;;;; Article saving, piping, and MIME commands (`O *`, `X m`, `K b/m`)

(defun nnus-summary--resolve-work-aids (&optional arg)
  "Resolve Process/Prefix target `aid' vector for prefix ARG.
Follows classic precedence: numeric ARG > active region > `#` process
marks (pushed and cleared) > current article."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary-work-targets arg))
         (res (nnus-summary-process-rpc "list" targets))
         (aids (or (plist-get res :resolved) [])))
    (when (= (length aids) 0)
      (user-error "No articles selected"))
    (when (and (plist-get targets :process)
               (> nnus-summary-process-count 0))
      (nnus-summary-process-rpc "kill")
      (nnus-summary-apply-local-mflags
       'all
       (lambda (mf)
         (logand mf (lognot nnus-mflag-processable)))))
    (when (use-region-p)
      (deactivate-mark))
    aids))

(defun nnus-summary--default-save-file (format)
  "Compute a default filename for saving in FORMAT."
  (let* ((dir (or nnus-mime-save-directory default-directory))
         (base (if (and (stringp nnus-summary-group-name)
                        (not (string-empty-p nnus-summary-group-name)))
                   nnus-summary-group-name
                 "nnus-saved"))
         (name (pcase format
                 ("mbox" (concat base ".mbox"))
                 ("body" (concat base ".txt"))
                 (_ base))))
    (expand-file-name name dir)))

(defun nnus-summary--aids-all-fetched-p (aids)
  "Return non-nil when every article in AIDS is known fetched locally."
  (and (> (length aids) 0)
       (cl-every
        (lambda (aid)
          (let ((found nil))
            (seq-doseq (row nnus-summary-rows)
              (when (eql (nnus-summary-row-aid row) aid)
                (setq found
                      (/= (logand (nnus-summary-row-mflags row)
                                  nnus-mflag-fetched)
                          0))))
            found))
        aids)))

(defun nnus-summary--save-articles-with-format
    (format append &optional arg filename)
  "Save Process/Prefix articles for ARG in FORMAT to FILENAME.
When APPEND is non-nil, append to FILENAME; when nil, overwrite on the
first article and append subsequent articles in the batch."
  (let* ((aids (nnus-summary--resolve-work-aids arg))
         (def-file (nnus-summary--default-save-file format))
         (def-dir (file-name-directory def-file))
         (def-name (file-name-nondirectory def-file))
         (dest
          (expand-file-name
           (or filename
               (read-file-name
                (format "%s %d article%s (%s) to: "
                        (if append "Append" "Write")
                        (length aids)
                        (if (= (length aids) 1) "" "s")
                        format)
                def-dir def-file nil def-name))))
         (final (if (file-directory-p dest)
                    (expand-file-name def-name dest)
                  dest)))
    (nnus-mime-save-articles
     (current-buffer) nnus-summary-view nnus-summary-gid
     aids format append final
     (nnus-summary--aids-all-fetched-p aids))))

;;;###autoload
(defun nnus-summary-save-article (&optional arg filename)
  "Save Process/Prefix articles for ARG using `nnus-summary-default-saver'.
Optional FILENAME skips the interactive file prompt."
  (interactive "P")
  (if filename
      (funcall nnus-summary-default-saver arg filename)
    (funcall nnus-summary-default-saver arg)))

;;;###autoload
(defun nnus-summary-save-article-mail (&optional arg filename)
  "Append Process/Prefix articles for ARG in Unix mbox format to FILENAME."
  (interactive "P")
  (nnus-summary--save-articles-with-format "mbox" t arg filename))

;;;###autoload
(defun nnus-summary-save-article-file (&optional arg filename)
  "Append Process/Prefix articles for ARG as raw RFC 5322 to FILENAME."
  (interactive "P")
  (nnus-summary--save-articles-with-format "raw" t arg filename))

;;;###autoload
(defun nnus-summary-write-article-file (&optional arg filename)
  "Write Process/Prefix articles for ARG as raw RFC 5322 to FILENAME.
Overwrites FILENAME when it already exists."
  (interactive "P")
  (nnus-summary--save-articles-with-format "raw" nil arg filename))

;;;###autoload
(defun nnus-summary-save-article-body-file (&optional arg filename)
  "Append Process/Prefix article bodies for ARG to FILENAME."
  (interactive "P")
  (nnus-summary--save-articles-with-format "body" t arg filename))

;;;###autoload
(defun nnus-summary-write-article-body-file (&optional arg filename)
  "Write Process/Prefix article bodies for ARG to FILENAME.
Overwrites FILENAME when it already exists."
  (interactive "P")
  (nnus-summary--save-articles-with-format "body" nil arg filename))

;;;###autoload
(defun nnus-summary-pipe-output (&optional arg command)
  "Pipe Process/Prefix articles for ARG into shell COMMAND (`|', `O p').
Honors `nnus-summary-pipe-output-default-command' and symbolic prefix
`r' (raw full RFC 5322 headers)."
  (interactive "P")
  (let* ((aids (nnus-summary--resolve-work-aids arg))
         (cmd (or command
                  nnus-summary-pipe-output-default-command
                  (read-shell-command
                   (format "Pipe %d article%s to command: "
                           (length aids)
                           (if (= (length aids) 1) "" "s")))))
         (fmt (if (memq nnus-summary-symbolic-arg '(?b b))
                  "body"
                "raw")))
    (when (string-empty-p (string-trim cmd))
      (user-error "Shell command must not be empty"))
    (nnus-mime-pipe-articles
     aids fmt cmd (nnus-summary--aids-all-fetched-p aids))))

;;;###autoload
(defun nnus-summary-save-parts (type dir &optional arg reverse)
  "Save MIME parts matching regexp TYPE to DIR for Process/Prefix ARG.
When REVERSE is non-nil, save parts whose MIME type does not match TYPE."
  (interactive
   (list (read-string "Save MIME parts matching regexp (default .*): "
                      nil nil ".*")
         (read-directory-name
          "Save parts into directory: "
          (or nnus-mime-save-directory default-directory))
         current-prefix-arg))
  (let* ((rx (if (string-empty-p (string-trim (or type "")))
                 ".*"
               type))
         (target-dir (expand-file-name dir))
         (aids (nnus-summary--resolve-work-aids arg)))
    (nnus-mime-save-matching-parts
     (current-buffer) nnus-summary-view nnus-summary-gid
     aids rx reverse target-dir
     (nnus-summary--aids-all-fetched-p aids))))

;;;###autoload
(defun nnus-summary-display-buttonized (&optional show-all-parts)
  "Display `*nnus-article*' fully MIME-buttonized (`K b').
With prefix argument SHOW-ALL-PARTS, also expand all branches of
`multipart/alternative'."
  (interactive "P")
  (nnus-article-enable-mime-buttons show-all-parts)
  (message "Article MIME buttons: %s"
           (if show-all-parts "all parts" "enabled")))

;;;###autoload
(defun nnus-summary-repair-multipart ()
  "Repair a broken multipart article missing `Content-Type' (`K m')."
  (interactive)
  (nnus-article-repair-multipart)
  (message "Repaired broken multipart structure"))

;;;; Limiting commands (`/' prefix and `x')

(defun nnus-summary--age-cutoff-seconds (days)
  "Return Unix seconds for local midnight (DAYS - 1) days ago.
Days are counted from midnight to midnight where today counts as
day one, matching classic newsreader age limiting."
  (let* ((now (append '(0 0 0) (nthcdr 3 (decode-time))))
         (delta (make-decoded-time :day (- (1- days))))
         (cutoff (encode-time (decoded-time-add now delta))))
    (floor (float-time cutoff))))

(defun nnus-summary--current-author-address ()
  "Return the parsed email address of the current row's author, or nil."
  (when-let* ((row (nnus-summary-row-at-point))
              (from (aref row 6)))
    (when (and (stringp from) (not (string-empty-p from)))
      (cadr (mail-extract-address-components from)))))

(defun nnus-summary--read-marks (prompt)
  "Prompt with PROMPT for one or more Gnus summary mark characters."
  (let ((cands '(" " "!" "?" "R" "r" "O" "E" "K" "Q"
                 "A" "F" "S" "." "#" "*" "%")))
    (seq-doseq (row nnus-summary-rows)
      (let* ((mf (nnus-summary-row-mflags row))
             (ch (cond
                  ((/= (logand mf nnus-mflag-sparse) 0) "Q")
                  ((/= (logand mf nnus-mflag-ticked) 0) "!")
                  ((/= (logand mf nnus-mflag-dormant) 0) "?")
                  ((/= (logand mf nnus-mflag-expirable) 0) "E")
                  ((/= (logand mf nnus-mflag-killed) 0) "K")
                  ((/= (logand mf nnus-mflag-unread) 0) " ")
                  (t "R"))))
        (cl-pushnew ch cands :test #'equal)))
    (completing-read prompt cands nil nil)))

(defun nnus-summary--apply-limit-result (res)
  "Apply daemon `view.limit.*' response RES to `*nnus-summary*'."
  (let ((snap (plist-get res :snap))
        (total (or (plist-get res :total) 0))
        (unread (plist-get res :unread))
        (unseen (plist-get res :unseen))
        (depth (or (plist-get res :depth) 0))
        (label (or (plist-get res :label) ""))
        (pcount (plist-get res :process_count))
        (changed (eq (plist-get res :changed) t)))
    (setf nnus-summary-limit-depth depth
          (nnus-summary-s-limit-label (nnus-summary-st)) label)
    (when (integerp unread)
      (setq nnus-summary-unread unread))
    (when (integerp unseen)
      (setq nnus-summary-unseen unseen))
    (when (integerp pcount)
      (setq nnus-summary-process-count pcount))
    (when changed
      (setq nnus-summary-total total)
      (nnus-summary-adopt-snap snap nil))
    res))

(defun nnus-summary--report-limit-result (res)
  "Apply and announce `view.limit.push' result RES."
  (let ((unk (or (plist-get res :unknown) 0))
        (part (eq (plist-get res :partial) t))
        (unidx (or (plist-get res :unindexed) 0)))
    (nnus-summary--apply-limit-result res)
    (cond
     ((and (eq (plist-get res :changed) t) part (> unidx 0))
      (message "Limit: %d articles (partial: %d unindexed)"
               (or (plist-get res :total) 0) unidx))
     ((and (eq (plist-get res :changed) t) (> unk 0))
      (message "Limit: %d articles (%d unknown)"
               (or (plist-get res :total) 0) unk)))
    res))

(defun nnus-summary-limit-push (op &rest args)
  "Push limit OP with keyword ARGS via `view.limit.push'.
Returns the full daemon response plist (or nil when dispatched
asynchronously on large views)."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (append (list :view nnus-summary-view :op op) args)))
    (setf (nnus-summary-s-view-op-seq (nnus-summary-st)) (1+ (nnus-summary-s-view-op-seq (nnus-summary-st))))
    (if (and (nnus-summary-async-view-op-p)
             (not (member op '("insert-old" "insert-new"))))
        (nnus-summary-run-view-op-async
         "view.limit.push" params "filtering..."
         #'nnus-summary--report-limit-result "Limit failed")
      (condition-case err
          (let ((res (car (nnus-ipc-call "view.limit.push" params))))
            (nnus-summary--report-limit-result res))
        (nnus-ipc-rpc-error
         (let* ((code (nth 1 err))
                (msg (or (nth 2 err) "Limit failed"))
                (data (nth 3 err))
                (unk (and (listp data) (plist-get data :unknown)))
                (unidx (and (listp data)
                            (plist-get data :unindexed))))
           (cond
            ((and (equal code "not_found")
                  (integerp unidx) (> unidx 0))
             (user-error "%s (%d unindexed)" msg unidx))
            ((and (equal code "not_found")
                  (integerp unk) (> unk 0))
             (user-error "%s (%d unknown)" msg unk))
            (t (user-error "%s" msg)))))))))

(defun nnus-summary--limit-regex-push (op pattern not-matching &rest extra)
  "Push regexp limit OP matching PATTERN with NOT-MATCHING and EXTRA.
Respects Emacs `case-fold-search' and ignores empty PATTERN."
  (when (and (stringp pattern) (not (equal "" pattern)))
    (let ((res (apply #'nnus-summary-limit-push
                      op
                      :pattern pattern
                      :exclude (if not-matching t :false)
                      :case_fold (if case-fold-search t :false)
                      extra)))
      (plist-get res :removed))))

;;;###autoload
(defun nnus-summary-limit-to-subject (subject &optional not-matching)
  "Limit `*nnus-summary*' to articles whose Subject matches SUBJECT.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude subject (regexp): "
            "Limit to subject (regexp): "))
         current-prefix-arg))
  (nnus-summary--limit-regex-push "subject" subject not-matching))

;;;###autoload
(defun nnus-summary-limit-to-author (from &optional not-matching)
  "Limit `*nnus-summary*' to articles whose From matches FROM.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (let ((default (nnus-summary--current-author-address)))
     (list (read-string
            (concat
             (if current-prefix-arg
                 "Exclude author (regexp"
               "Limit to author (regexp")
             (if default
                 (format ", default \"%s\"): " default)
               "): "))
            nil nil default)
           current-prefix-arg)))
  (nnus-summary--limit-regex-push "author" from not-matching))

;;;###autoload
(defun nnus-summary-limit-to-address (address &optional not-matching)
  "Limit `*nnus-summary*' to articles matching ADDRESS in From/To/Cc.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches.
Articles without stored `To'/`Cc' extra headers still match `From'
and are reported as unknown."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude address (regexp): "
            "Limit to address (regexp): "))
         current-prefix-arg))
  (nnus-summary--limit-regex-push "address" address not-matching))

;;;###autoload
(defun nnus-summary-limit-to-recipient
    (recipient &optional not-matching)
  "Limit `*nnus-summary*' to articles matching RECIPIENT in To or Cc.
Unlike `nnus-summary-limit-to-address', `From' is not matched.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (list (read-string
          (if current-prefix-arg
              "Exclude recipient (regexp): "
            "Limit to recipient (regexp): "))
         current-prefix-arg))
  (nnus-summary--limit-regex-push "recipient" recipient not-matching))

;;;###autoload
(defun nnus-summary-limit-to-extra (header regexp &optional not-matching)
  "Limit `*nnus-summary*' to articles matching extra HEADER by REGEXP.
When NOT-MATCHING (prefix argument) is non-nil, exclude matches."
  (interactive
   (let* ((hdrs (or nnus-summary-extra-headers '("To" "Cc" "Keywords")))
          (hdr (completing-read
                (if current-prefix-arg
                    "Exclude extra header: "
                  "Limit extra header: ")
                hdrs nil nil nil nil (car hdrs)))
          (rx (read-string
               (format "%s header %s (regexp): "
                       (if current-prefix-arg "Exclude" "Limit to")
                       hdr))))
     (list hdr rx current-prefix-arg)))
  (nnus-summary--limit-regex-push
   "extra" regexp not-matching :header header))

;;;###autoload
(defun nnus-summary-limit-to-unread (&optional all)
  "Limit `*nnus-summary*' to articles that are not marked as read.
By default, keeps unread, ticked (`!'), and dormant (`?') articles.
With prefix argument ALL, keep strictly pure unread articles only."
  (interactive "P")
  (plist-get
   (nnus-summary-limit-push "unread" :strict (if all t :false))
   :removed))

;;;###autoload
(defun nnus-summary-limit-to-marks (marks &optional reverse)
  "Limit `*nnus-summary*' to articles marked with any char in MARKS.
MARKS is a string of mark characters such as \"!?\".  When REVERSE
\(prefix argument) is non-nil, exclude articles with those marks."
  (interactive
   (list (nnus-summary--read-marks "Marks: ")
         current-prefix-arg))
  (plist-get
   (nnus-summary-limit-push
    "marks"
    :marks (if (listp marks) (concat marks) (or marks ""))
    :exclude (if reverse t :false))
   :removed))

;;;###autoload
(defun nnus-summary-limit-exclude-marks (marks &optional _reverse)
  "Exclude articles in `*nnus-summary*' marked with any char in MARKS.
MARKS is a string of mark characters such as \"DK\"."
  (interactive
   (list (nnus-summary--read-marks "Marks: ")
         current-prefix-arg))
  (nnus-summary-limit-to-marks marks t))

;;;###autoload
(defun nnus-summary-limit-to-age (age &optional younger-p)
  "Limit `*nnus-summary*' to articles older than (or equal) AGE days.
Days are counted from local midnight to midnight, where today counts
as day one.  With prefix argument YOUNGER-P, limit to articles
strictly younger than AGE days."
  (interactive
   (let* ((younger current-prefix-arg)
          (days (read-number
                 (if younger
                     "Limit to articles younger than days: "
                   "Limit to articles older than days: "))))
     (list days younger)))
  (let ((cutoff (nnus-summary--age-cutoff-seconds age)))
    (plist-get
     (nnus-summary-limit-push
      "age"
      :days age
      :cutoff cutoff
      :younger (if younger-p t :false))
     :removed)))

;;;###autoload
(defun nnus-summary-limit-to-articles (n)
  "Limit `*nnus-summary*' to Process/Prefix target articles N.
With numeric prefix N, limit to the next (or previous) N articles.
Without a prefix, limit to the `#` process-marked articles (clearing
process marks), or the current article if none are marked."
  (interactive "P")
  (let* ((aid (nnus-summary-aid-at-point))
         (targets
          (cond
           ((integerp n)
            (list :n n :current aid))
           ((consp n)
            (list :n (prefix-numeric-value n) :current aid))
           ((use-region-p)
            (let ((reg (nnus-summary-region-aids
                        (region-beginning) (region-end))))
              (if reg
                  (list :region reg :current aid)
                (list :process t :current aid))))
           (t (list :process t :current aid)))))
    (plist-get
     (nnus-summary-limit-push "articles" :targets targets)
     :removed)))

;;;###autoload
(defun nnus-summary-limit-to-unseen ()
  "Limit `*nnus-summary*' to unseen articles."
  (interactive)
  (plist-get (nnus-summary-limit-push "unseen") :removed))

;;;###autoload
(defun nnus-summary-limit-to-replied (&optional unreplied)
  "Limit `*nnus-summary*' to replied articles.
With prefix argument UNREPLIED, limit to unreplied articles instead."
  (interactive "P")
  (plist-get
   (nnus-summary-limit-push
    "replied" :exclude (if unreplied t :false))
   :removed))

;;;###autoload
(defun nnus-summary-limit-to-singletons (&optional threadsp)
  "Limit `*nnus-summary*' to single-article threads.
With prefix argument THREADSP, limit to multi-article threads."
  (interactive "P")
  (let ((res (nnus-summary-limit-push
              "singletons" :exclude (if threadsp t :false))))
    (when (and res (not (eq (plist-get res :changed) t)))
      (message "No messages matched"))
    (plist-get res :removed)))

;;;###autoload
(defun nnus-summary-limit-exclude-dormant ()
  "Hide all dormant (`?') articles in `*nnus-summary*'."
  (interactive)
  (plist-get (nnus-summary-limit-push "exclude-dormant") :removed))

;;;###autoload
(defun nnus-summary-limit-include-dormant ()
  "Display hidden dormant (`?') articles from this view's base set."
  (interactive)
  (plist-get (nnus-summary-limit-push "include-dormant") :removed))

;;;###autoload
(defun nnus-summary-limit-exclude-childless-dormant ()
  "Hide dormant (`?') articles that have no visible children."
  (interactive)
  (plist-get
   (nnus-summary-limit-push "exclude-childless-dormant")
   :removed))

;;;###autoload
(defun nnus-summary-limit-include-thread (&optional thread-only)
  "Include hidden articles belonging to the current article's thread.
Also includes hidden articles in the view's base set sharing the
same simplified subject, pushing a single limit frame.  With prefix
argument THREAD-ONLY, restrict `*nnus-summary*' strictly to that
thread."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (plist-get
     (nnus-summary-limit-push
      "include-thread"
      :targets (list :current aid)
      :thread_only (if thread-only t :false))
     :removed)))

;;;###autoload
(defun nnus-summary-limit-to-display-predicate ()
  "Limit `*nnus-summary*' using the group's `display' parameter.
Honors buffer-local `nnus-summary-display-predicate' when non-nil;
otherwise evaluates `group_info.params.display' on `nnusd'."
  (interactive)
  (let ((args (when nnus-summary-display-predicate
                (list :predicate nnus-summary-display-predicate))))
    (plist-get
     (apply #'nnus-summary-limit-push "display-predicate" args)
     :removed)))

;;;###autoload
(defun nnus-summary-limit-mark-excluded-as-read (&optional all)
  "Mark all unread articles excluded by active limits as read (`/ C').
By default, skips excluded ticked (`!') and dormant (`?') articles.
With prefix argument ALL, mark excluded ticked and dormant articles
read as well."
  (interactive "P")
  (let* ((res (nnus-summary-apply-marks
               "read" nil "excluded" (and all t)))
         (n (length (or (plist-get res :resolved) []))))
    (message "Marked %d excluded article%s as read"
             n (if (= n 1) "" "s"))
    n))

;;;###autoload
(defun nnus-summary-insert-old-articles (&optional all)
  "Insert older or already-read articles from this group (`/ o').
With numeric prefix ALL, insert that many newest older articles.
With non-numeric prefix ALL (`C-u'), insert all older articles
without prompting.  Otherwise prompt when more than
`nnus-summary-large-group-threshold' older articles are available."
  (interactive "P")
  (let* ((args
          (cond
           ((integerp all)
            (list :count (max 0 all) :all :false))
           (all
            (list :all t))
           ((integerp nnus-summary-large-group-threshold)
            (list :all :false
                  :max_auto nnus-summary-large-group-threshold))
           (t (list :all t))))
         (res (apply #'nnus-summary-limit-push "insert-old" args)))
    (cond
     ((eq (plist-get res :prompt_needed) t)
      (let* ((avail (or (plist-get res :available) 0))
             (input (read-string
                     (format
                      "How many articles from %s (default %d): "
                      nnus-summary-group-name avail)
                     nil nil (number-to-string avail)))
             (num (if (string-match-p "^[ \t]*$" input)
                      avail
                    (string-to-number input))))
        (if (<= num 0)
            0
          (let ((r2 (nnus-summary-limit-push
                     "insert-old" :count num :all :false)))
            (plist-get r2 :removed)))))
     ((not (eq (plist-get res :changed) t))
      (message "No old news.")
      0)
     (t
      (plist-get res :removed)))))

;;;###autoload
(defun nnus-summary-insert-new-articles ()
  "Insert newly arrived articles into `*nnus-summary*' (`/ N').
Adopts locally synced new articles immediately; if none are queued
on a remote NNTP server, starts a non-blocking background sync."
  (interactive)
  (let* ((res (nnus-summary-limit-push "insert-new" :sync_remote t))
         (changed (eq (plist-get res :changed) t))
         (added (or (plist-get res :available) 0))
         (job (plist-get res :job)))
    (cond
     (changed
      (setq nnus-summary-snap-next nil
            nnus-summary-pending-new 0)
      (message "Inserted %d new article%s"
               added (if (= added 1) "" "s"))
      (plist-get res :removed))
     (job
      (setq nnus-summary-sync-job job
            nnus-summary-status (format "syncing #%d..." job))
      (nnus-summary-repaint-header)
      (message "Checking %s for new articles in background..."
               nnus-summary-group-name)
      0)
     (t
      (message "No gnus is bad news")
      0))))

;;;###autoload
(defun nnus-summary-pop-limit (&optional total)
  "Restore the previous Summary limit (`/ w').
With prefix argument TOTAL (`C-u / w'), pop all active limits and
restore the view's base snapshot."
  (interactive "P")
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (setf (nnus-summary-s-view-op-seq (nnus-summary-st)) (1+ (nnus-summary-s-view-op-seq (nnus-summary-st)))
        nnus-summary-status nil)
  (condition-case err
      (let ((res (car (nnus-ipc-call
                       "view.limit.pop"
                       (list :view nnus-summary-view
                             :all (if total t :false))))))
        (nnus-summary--apply-limit-result res)
        (plist-get res :removed))
    (nnus-ipc-rpc-error
     (user-error "%s" (or (nth 2 err) "No limit to pop")))))

;;;; Threading fold, hide, navigation, kill, and rethread (`T *')

(defun nnus-summary--thread-rpc (op &rest args)
  "Send `view.thread' with OP and keyword ARGS for the active view."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (append (list :view nnus-summary-view :op op) args)))
    (car (nnus-ipc-call "view.thread" params))))

(defun nnus-summary--thread-rpc-async
    (op args keep-screen-row &optional on-done)
  "Dispatch `view.thread' for OP and ARGS asynchronously on large views.
Applies results with KEEP-SCREEN-ROW and optional ON-DONE callback
guarded by the buffer's active view-operation sequence counter."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (setf (nnus-summary-s-view-op-seq (nnus-summary-st)) (1+ (nnus-summary-s-view-op-seq (nnus-summary-st))))
  (nnus-summary-run-view-op-async
   "view.thread"
   (append (list :view nnus-summary-view :op op) args)
   "threading..."
   (lambda (res)
     (if on-done
         (funcall on-done res)
       (when (eq (plist-get res :changed) t)
         (nnus-summary--apply-thread-result res keep-screen-row))
       (nnus-summary-repaint-header)))
   "Thread operation failed"))

(defun nnus-summary--apply-thread-result
    (res &optional keep-screen-row)
  "Apply daemon `view.thread' response RES to `*nnus-summary*'.
When KEEP-SCREEN-ROW is non-nil, keep the landing row's screen line."
  (let ((snap (plist-get res :snap))
        (total (or (plist-get res :total) 0))
        (unread (plist-get res :unread))
        (unseen (plist-get res :unseen))
        (mode-str (plist-get res :mode))
        (target-aid (plist-get res :article_id))
        (target-idx (plist-get res :index))
        (changed (eq (plist-get res :changed) t)))
    (when (integerp unread)
      (setq nnus-summary-unread unread))
    (when (integerp unseen)
      (setq nnus-summary-unseen unseen))
    (when (stringp mode-str)
      (setq nnus-summary-layout-mode
            (if (equal mode-str "flat") 'flat 'threaded)))
    (cond
     ((and changed (integerp snap) (not (eql snap nnus-summary-snap)))
      (setq nnus-summary-total total)
      (nnus-summary-adopt-snap
       snap keep-screen-row target-aid t))
     ((and (integerp target-idx) (> total 0))
      (unless (nnus-summary-goto-index target-idx)
        (nnus-summary-show-index
         target-idx (/ (nnus-summary-page-height) 3))))
     ((and target-aid (> total 0))
      (unless (nnus-summary-goto-aid-in-buffer target-aid)
        (nnus-summary-adopt-snap
         (or snap nnus-summary-snap) keep-screen-row target-aid t))))
    res))

;;;###autoload
(defun nnus-summary-hide-thread ()
  "Collapse the subthread rooted at the current article (`T h')."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let ((res (nnus-summary--thread-rpc "collapse" :article_id aid)))
      (when (eq (plist-get res :changed) t)
        (nnus-summary--apply-thread-result res t)
        t))))

;;;###autoload
(defun nnus-summary-show-thread ()
  "Expand the collapsed subthread at the current article (`T s')."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let ((res (nnus-summary--thread-rpc "expand" :article_id aid)))
      (when (eq (plist-get res :changed) t)
        (nnus-summary--apply-thread-result res t)
        t))))

;;;###autoload
(defun nnus-summary-hide-all-threads ()
  "Collapse all top-level threads that have children (`T H')."
  (interactive)
  (let* ((aid (nnus-summary-aid-at-point))
         (args (when aid (list :article_id aid))))
    (if (nnus-summary-async-view-op-p)
        (nnus-summary--thread-rpc-async "collapse-all" args nil)
      (let ((res (apply #'nnus-summary--thread-rpc "collapse-all" args)))
        (when (eq (plist-get res :changed) t)
          (nnus-summary--apply-thread-result res nil))
        (eq (plist-get res :changed) t)))))

;;;###autoload
(defun nnus-summary-show-all-threads ()
  "Expand all collapsed threads in `*nnus-summary*' (`T S')."
  (interactive)
  (let* ((aid (nnus-summary-aid-at-point))
         (args (when aid (list :article_id aid))))
    (if (nnus-summary-async-view-op-p)
        (nnus-summary--thread-rpc-async "expand-all" args t)
      (let ((res (apply #'nnus-summary--thread-rpc "expand-all" args)))
        (when (eq (plist-get res :changed) t)
          (nnus-summary--apply-thread-result res t))
        (eq (plist-get res :changed) t)))))

;;;###autoload
(defun nnus-summary-toggle-threads (&optional arg)
  "Toggle threaded display in `*nnus-summary*'.
If prefix argument ARG is a positive number, turn threading on; if
zero or negative, switch to flat display."
  (interactive "P")
  (let* ((aid (nnus-summary-aid-at-point))
         (params (when aid (list :article_id aid))))
    (when arg
      (setq params
            (append params
                    (list :threaded
                          (if (> (prefix-numeric-value arg) 0)
                              t
                            :false)))))
    (if (nnus-summary-async-view-op-p)
        (nnus-summary--thread-rpc-async
         "toggle-threading" params nil
         (lambda (res)
           (let ((mode-str (plist-get res :mode)))
             (nnus-summary--apply-thread-result res nil)
             (message "Threading is now %s"
                      (if (equal mode-str "flat") "off" "on")))))
      (let* ((res (apply #'nnus-summary--thread-rpc
                         "toggle-threading" params))
             (mode-str (plist-get res :mode)))
        (nnus-summary--apply-thread-result res nil)
        (message "Threading is now %s"
                 (if (equal mode-str "flat") "off" "on"))
        (not (equal mode-str "flat"))))))

;;;###autoload
(defun nnus-summary-kill-thread (&optional unmark)
  "Mark all articles in the current subthread.
Without prefix UNMARK, mark the subthread killed (`K') and move to
the next unread article.  With positive prefix, clear marks to
unread; with zero prefix, mark expirable (`E') and advance to next
unread; with negative prefix, tick (`!') the subthread.  Honors
`nnus-summary-hide-killed-threads'."
  (interactive "P")
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let* ((num (when unmark (prefix-numeric-value unmark)))
           (mark-kind (cond
                       ((null num) "killed")
                       ((> num 0) "unread")
                       ((= num 0) "expirable")
                       (t "ticked")))
           (res (nnus-summary--thread-rpc
                 "kill"
                 :article_id aid
                 :mark mark-kind
                 :hide_killed (if nnus-summary-hide-killed-threads
                                  t :false)))
           (affected (or (plist-get res :affected) []))
           (snap (plist-get res :snap)))
      (if (and (integerp snap) (not (eql snap nnus-summary-snap)))
          (nnus-summary--apply-thread-result res t)
        (let ((op-str (pcase mark-kind
                        ("ticked" "tick")
                        (_ mark-kind))))
          (when (> (length affected) 0)
            (nnus-summary-apply-local-mflags
             affected
             (lambda (old)
               (nnus-summary-mflags-for-op old op-str)))))
        (nnus-summary--apply-thread-result res t)
        (nnus-summary-repaint-header))
      (length affected))))

;;;###autoload
(defun nnus-summary-rethread-current ()
  "Force threading on and rethread the current article's thread (`T t')."
  (interactive)
  (let ((aid (nnus-summary-aid-at-point)))
    (unless aid
      (user-error "No article on current line"))
    (let ((res (nnus-summary--thread-rpc "rethread" :article_id aid)))
      (nnus-summary--apply-thread-result res nil)
      aid)))

;;;###autoload
(defun nnus-summary-next-thread (&optional n)
  "Move to the Nth next thread at the same or shallower level (`T n').
If N is negative, move backward instead.  Returns the unfulfilled
step count (0 when all steps succeeded)."
  (interactive "p")
  (let* ((count (or n 1))
         (op (if (< count 0) "prev" "next"))
         (aid (nnus-summary-aid-at-point))
         (args (list :n (abs count))))
    (when aid
      (setq args (append args (list :article_id aid))))
    (let* ((res (apply #'nnus-summary--thread-rpc op args))
           (rem (or (plist-get res :remaining) 0)))
      (nnus-summary--apply-thread-result res nil)
      (when (> rem 0)
        (message "No more threads"))
      rem)))

;;;###autoload
(defun nnus-summary-prev-thread (&optional n)
  "Move to the Nth previous thread at the same or shallower level (`T p').
Returns the unfulfilled step count."
  (interactive "p")
  (nnus-summary-next-thread (- (or n 1))))

;;;###autoload
(defun nnus-summary-down-thread (&optional n)
  "Move down N child levels in the current thread (`T d').
If N is negative, move up parent levels instead.  Returns the
unfulfilled step count."
  (interactive "p")
  (let* ((count (or n 1))
         (op (if (< count 0) "up" "down"))
         (aid (nnus-summary-aid-at-point))
         (args (list :n (abs count))))
    (when aid
      (setq args (append args (list :article_id aid))))
    (let* ((res (apply #'nnus-summary--thread-rpc op args))
           (rem (or (plist-get res :remaining) 0)))
      (nnus-summary--apply-thread-result res nil)
      (when (> rem 0)
        (message "Can't go further"))
      rem)))

;;;###autoload
(defun nnus-summary-up-thread (&optional n)
  "Move up N parent levels in the current thread (`T u').
If N is negative, move down child levels instead.  Returns the
unfulfilled step count."
  (interactive "p")
  (nnus-summary-down-thread (- (or n 1))))

;;;###autoload
(defun nnus-summary-top-thread ()
  "Move to the root (`depth 0') of the current thread (`T o')."
  (interactive)
  (let* ((aid (nnus-summary-aid-at-point))
         (args (when aid (list :article_id aid)))
         (res (apply #'nnus-summary--thread-rpc "top" args)))
    (nnus-summary--apply-thread-result res nil)
    (plist-get res :article_id)))

;;;; Summary sorting commands (`C-c C-s *')

(defun nnus-summary--apply-sort-result (by res)
  "Apply and announce `view.sort' response RES for criterion BY."
  (let ((snap (plist-get res :snap))
        (total (or (plist-get res :total) 0))
        (unread (plist-get res :unread))
        (unseen (plist-get res :unseen))
        (label (or (plist-get res :label) ""))
        (unk (or (plist-get res :unknown) 0)))
    (setq nnus-summary-sort-label label
          nnus-summary-total total)
    (when (integerp unread)
      (setq nnus-summary-unread unread))
    (when (integerp unseen)
      (setq nnus-summary-unseen unseen))
    (when (integerp snap)
      (nnus-summary-adopt-snap snap nil nil t))
    (cond
     ((equal by "original")
      (message "Sorted by original order"))
     ((> unk 0)
      (message "Sorted by %s (%d without header sorted last)"
               label unk))
     (t
      (message "Sorted by %s" label)))
    res))

(defun nnus-summary--sort-by (by &optional reverse extra-header)
  "Sort `*nnus-summary*' by criterion BY via daemon `view.sort'.
When REVERSE is non-nil, invert the order.  EXTRA-HEADER names the
target header when BY is \"extra\"."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary-view
                      :by by
                      :reverse (if reverse t :false)
                      :case_fold (if case-fold-search t :false))))
    (when (and (stringp extra-header)
               (not (string-empty-p extra-header)))
      (setq params (plist-put params :header extra-header)))
    (setf (nnus-summary-s-view-op-seq (nnus-summary-st)) (1+ (nnus-summary-s-view-op-seq (nnus-summary-st))))
    (if (nnus-summary-async-view-op-p)
        (nnus-summary-run-view-op-async
         "view.sort" params "sorting..."
         (lambda (res) (nnus-summary--apply-sort-result by res))
         "Sort failed")
      (let ((res (car (nnus-ipc-call "view.sort" params))))
        (nnus-summary--apply-sort-result by res)))))

;;;###autoload
(defun nnus-summary-sort-by-number (&optional reverse)
  "Sort `*nnus-summary*' by article number.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "number" reverse))

;;;###autoload
(defun nnus-summary-sort-by-most-recent-number (&optional reverse)
  "Sort `*nnus-summary*' by most recent article number.
In threaded mode, sorts descending by each thread's highest article
number; in flat mode, sorts ascending by article number.  With
prefix argument REVERSE, invert the order."
  (interactive "P")
  (nnus-summary--sort-by "most-recent-number" reverse))

;;;###autoload
(defun nnus-summary-sort-by-date (&optional reverse)
  "Sort `*nnus-summary*' by article date.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "date" reverse))

;;;###autoload
(defun nnus-summary-sort-by-most-recent-date (&optional reverse)
  "Sort `*nnus-summary*' by most recent article date.
In threaded mode, sorts descending by each thread's latest date; in
flat mode, sorts ascending by date.  With prefix argument REVERSE,
invert the order."
  (interactive "P")
  (nnus-summary--sort-by "most-recent-date" reverse))

;;;###autoload
(defun nnus-summary-sort-by-author (&optional reverse)
  "Sort `*nnus-summary*' alphabetically by author.
Honors `case-fold-search'.  With prefix argument REVERSE, invert."
  (interactive "P")
  (nnus-summary--sort-by "author" reverse))

;;;###autoload
(defun nnus-summary-sort-by-recipient (&optional reverse)
  "Sort `*nnus-summary*' alphabetically by recipient.
Articles without a stored `To' header are always placed last.
Honors `case-fold-search'.  With prefix argument REVERSE, invert."
  (interactive "P")
  (nnus-summary--sort-by "recipient" reverse))

;;;###autoload
(defun nnus-summary-sort-by-subject (&optional reverse)
  "Sort `*nnus-summary*' by subject ignoring `Re:' prefixes.
Honors `case-fold-search'.  With prefix argument REVERSE, invert."
  (interactive "P")
  (nnus-summary--sort-by "subject" reverse))

;;;###autoload
(defun nnus-summary-sort-by-lines (&optional reverse)
  "Sort `*nnus-summary*' by article line count.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "lines" reverse))

;;;###autoload
(defun nnus-summary-sort-by-chars (&optional reverse)
  "Sort `*nnus-summary*' by article byte size.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "chars" reverse))

;;;###autoload
(defun nnus-summary-sort-by-newsgroups (&optional reverse)
  "Sort `*nnus-summary*' alphabetically by newsgroups.
Derived from active group memberships for crossposted articles.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "newsgroups" reverse))

;;;###autoload
(defun nnus-summary-sort-by-extra (&optional reverse header)
  "Sort `*nnus-summary*' by an extra header.
Prompts for HEADER from `nnus-summary-extra-headers' when called
interactively.  Articles without the header are always placed last.
With prefix argument REVERSE, sort present rows in reverse order."
  (interactive
   (let* ((hdrs (or nnus-summary-extra-headers '("To" "Cc" "Keywords")))
          (hdr (completing-read "Sort by extra header: "
                                hdrs nil nil nil nil (car hdrs))))
     (list current-prefix-arg hdr)))
  (let ((h (string-trim (or header ""))))
    (when (string-empty-p h)
      (user-error "No extra header specified"))
    (nnus-summary--sort-by "extra" reverse h)))

;;;###autoload
(defun nnus-summary-sort-by-marks (&optional reverse)
  "Sort `*nnus-summary*' by primary article mark.
With prefix argument REVERSE, sort in reverse order."
  (interactive "P")
  (nnus-summary--sort-by "marks" reverse))

;;;###autoload
(defun nnus-summary-sort-by-random (&optional reverse)
  "Sort `*nnus-summary*' into a pseudorandom order.
With prefix argument REVERSE, invert the shuffled order."
  (interactive "P")
  (nnus-summary--sort-by "random" reverse))

;;;###autoload
(defun nnus-summary-sort-by-original (&optional _reverse)
  "Restore the initial default Summary sort order.
Optional prefix argument _REVERSE is accepted for key binding
consistency with other sort commands and is ignored."
  (interactive "P")
  (nnus-summary--sort-by "original" nil))

;;;; Persistent articles, Agent controls, and local expiry

(defun nnus-summary--persist-articles (to-persistent &optional arg)
  "Migrate Process/Prefix articles to or from `Pool::Persistent'.
When TO-PERSISTENT is non-nil, move articles into the persistent
pool (`*'); otherwise move them back to cache (`M-*').  Prefix ARG
follows Gnus Process/Prefix rules."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary-work-targets arg))
         (used-process (and (plist-get targets :process)
                            (> nnus-summary-process-count 0)))
         (method (if to-persistent "article.persist" "article.unpersist"))
         (sync-p (and (fboundp 'nnus-ipc-should-wait-p)
                      (nnus-ipc-should-wait-p t nil)))
         (res (car (nnus-ipc-call
                    method
                    (list :view nnus-summary-view
                          :targets targets
                          :clear_process t
                          :sync (if sync-p t :false)))))
         (resolved (or (plist-get res :resolved) []))
         (migrated (or (plist-get res :migrated) 0))
         (already (or (plist-get res :already) 0))
         (skipped (or (plist-get res :skipped) 0))
         (pending (or (plist-get res :pending_fetch) 0))
         (job (plist-get res :job)))
    (when (use-region-p)
      (deactivate-mark))
    (when used-process
      (setq nnus-summary-process-count 0)
      (nnus-summary-apply-local-mflags
       'all
       (lambda (mf)
         (logand mf (lognot nnus-mflag-processable))))
      (nnus-summary-repaint-footer))
    (when (and (> migrated 0) (> (length resolved) 0))
      (if (and (= skipped 0) (= pending 0))
          (nnus-summary-apply-local-mflags
           resolved
           (lambda (mf)
             (if to-persistent
                 (logior mf
                         nnus-mflag-persistent
                         nnus-mflag-fetched)
               (logand mf (lognot nnus-mflag-persistent)))))
        (nnus-summary-refresh-visible)))
    (when (and (> pending 0) job)
      (setq nnus-summary-sync-job job
            nnus-summary-status (format "persisting #%d..." job))
      (nnus-summary-repaint-header))
    (when (not used-process)
      (let ((step (if arg (prefix-numeric-value arg) 1)))
        (when (/= step 0)
          (nnus-summary-next-line step))))
    (if (> pending 0)
        (message "Persisting %d article%s in background%s%s"
                 pending (if (= pending 1) "" "s")
                 (if job (format " (job #%d)" job) "")
                 (if (> migrated 0)
                     (format " (%d local done)" migrated)
                   ""))
      (message "%s %d article%s%s%s"
               (if to-persistent "Persisted" "Unpersisted")
               migrated
               (if (= migrated 1) "" "s")
               (if (> already 0)
                   (format " (%d already)" already)
                 "")
               (if (> skipped 0)
                   (format " (%d skipped)" skipped)
                 "")))
    res))

;;;###autoload
(defun nnus-cache-enter-article (&optional n)
  "Persist the next N (or process-marked) articles (`*')."
  (interactive "P")
  (nnus-summary--persist-articles t n))

;;;###autoload
(defun nnus-cache-remove-article (&optional n)
  "Remove the next N (or process-marked) articles from persistent (`M-*')."
  (interactive "P")
  (nnus-summary--persist-articles nil n))

;;;###autoload
(defun nnus-summary-limit-include-cached ()
  "Limit `*nnus-summary*' to persistent (`*') articles (`/ *')."
  (interactive)
  (plist-get (nnus-summary-limit-push "persistent") :removed))

;;;###autoload
(defun nnus-summary-insert-cached-articles ()
  "Insert all persistent (`*') articles for this group (`Y c')."
  (interactive)
  (let ((prev nnus-summary-total))
    (condition-case nil
        (let* ((res (nnus-summary-limit-push "include-persistent"))
               (added (max 0 (- nnus-summary-total prev))))
          (when res
            (if (> added 0)
                (message "Inserted %d persistent article%s"
                         added (if (= added 1) "" "s"))
              (message
               "No additional persistent articles for this group")))
          res)
      (user-error
       (message "No persistent articles for this group")
       nil))))

;;;###autoload
(defun nnus-summary-expire-thread ()
  "Mark all articles in the current subthread as expirable (`T E')."
  (interactive)
  (nnus-summary-kill-thread 0))

(defun nnus-summary--run-expire (now)
  "Run local cache expiry and compaction for this group.
When NOW is non-nil, expire `E'-marked articles immediately."
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let* ((res (car (nnus-ipc-call
                    "expire.run"
                    (list :groups (vector nnus-summary-gid)
                          :now (if now t :false)
                          :compact t
                          :sync :false))))
         (job (plist-get res :job)))
    (when job
      (setq nnus-summary-sync-job job
            nnus-summary-status
            (format "expiring #%d..." job))
      (nnus-summary-repaint-header))
    (message "Started local expiry for %s%s"
             nnus-summary-group-name
             (if job (format " (job #%d)" job) ""))
    res))

;;;###autoload
(defun nnus-summary-expire-articles ()
  "Run local cache expiry and compaction for the current group (`B e')."
  (interactive)
  (nnus-summary--run-expire nil))

;;;###autoload
(defun nnus-summary-expire-articles-now ()
  "Immediately expire `E'-marked local articles in this group (`B C-M-e')."
  (interactive)
  (when (or nnus-expert-user
            (not (called-interactively-p 'interactive))
            (yes-or-no-p
             (format "Expire all E-marked articles in %s now? "
                     nnus-summary-group-name)))
    (nnus-summary--run-expire t)))

(defvar nnus-summary--last-move-target nil
  "Last destination group name chosen for `B m', `B c', or `B B'.")

(defvar-local nnus-summary--create-ctx nil
  "Target context plist `(:buf :view :gid :group)' for `B I' compose.")

(defun nnus-summary--read-target-group (prompt)
  "Read a destination group name with PROMPT and cached completion."
  (let* ((res (ignore-errors
                (car (nnus-ipc-call
                      "group.list"
                      '(:min_level 1 :max_level 9)))))
         (rows (plist-get res :rows))
         (names nil))
    (when (vectorp rows)
      (dotimes (i (length rows))
        (push (aref (aref rows i) 5) names)))
    (setq names (nreverse names))
    (let* ((def nnus-summary--last-move-target)
           (full (if (and def (not (string-empty-p def)))
                     (format "%s (default %s): " prompt def)
                   (format "%s: " prompt)))
           (choice (string-trim
                    (completing-read full names nil nil nil nil def))))
      (when (string-empty-p choice)
        (user-error "Destination group must not be empty"))
      (setq nnus-summary--last-move-target choice)
      choice)))

(defun nnus-summary--clear-local-process-marks ()
  "Clear local process mark visual state in `*nnus-summary*'."
  (setq nnus-summary-process-count 0)
  (nnus-summary-apply-local-mflags
   'all
   (lambda (mf)
     (logand mf (lognot nnus-mflag-processable))))
  (nnus-summary-repaint-footer))

(defun nnus-summary--sync-after-mutation (buf view-id &optional aid)
  "Adopt pending snapshot or refresh visible rows in BUF for VIEW-ID.
When AID is non-nil, anchor the refreshed view on AID."
  (when (buffer-live-p buf)
    (with-current-buffer buf
      (when (and view-id (eql nnus-summary-view view-id))
        (setq nnus-summary-status nil)
        (if nnus-summary-snap-next
            (nnus-summary-adopt-snap
             nnus-summary-snap-next (null aid) aid)
          (nnus-summary-refresh-visible)
          (nnus-summary-repaint-header))))))

(defun nnus-summary--transfer-articles
    (method label to-group &optional arg extra-params)
  "Dispatch writable transfer RPC METHOD for Process/Prefix ARG.
LABEL names the operation in status messages, TO-GROUP specifies the
destination group (supporting `SERVER:GROUP' or bare names), and
EXTRA-PARAMS appends method-specific plist keys.  Executes
asynchronously without blocking Emacs."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((dst (string-trim (or to-group "")))
         (targets (nnus-summary-work-targets arg))
         (used-process (and (plist-get targets :process)
                            (> nnus-summary-process-count 0)))
         (buf (current-buffer))
         (vid nnus-summary-view)
         (params (append
                  (list :view vid
                        :targets targets
                        :to_group dst
                        :create_target t
                        :clear_process t
                        :sync :false)
                  extra-params)))
    (when (string-empty-p dst)
      (user-error "Destination group must not be empty"))
    (when (use-region-p)
      (deactivate-mark))
    (setq nnus-summary-status (format "%s..." label))
    (nnus-summary-repaint-header)
    (nnus-ipc-call-async
     method
     params
     (lambda (res _blob)
       (let* ((moved (plist-get res :moved))
              (copied (plist-get res :copied))
              (cnt (or moved copied 0))
              (tgrp (or (plist-get res :target_group) dst))
              (queued (or (plist-get res :queued_oplog) 0)))
         (when (buffer-live-p buf)
           (with-current-buffer buf
             (when (eql nnus-summary-view vid)
               (when used-process
                 (nnus-summary--clear-local-process-marks))
               (if moved
                   (nnus-summary--sync-after-mutation buf vid)
                 (setq nnus-summary-status nil)
                 (nnus-summary-repaint-header)))))
         (message "%s %d article%s to `%s'%s"
                  (capitalize label)
                  cnt
                  (if (= cnt 1) "" "s")
                  tgrp
                  (if (> queued 0)
                      (format " (%d queued for background sync)" queued)
                    ""))))
     (nnus-summary--rpc-error-cb buf vid (capitalize label)))))

(defun nnus-summary--rpc-error-cb (buf vid label)
  "Return an async RPC error callback clearing status for BUF and VID.
LABEL prefixes the echo-area failure notice."
  (lambda (err)
    (let ((msg (or (and (listp err) (plist-get err :msg))
                   (format "%s" err))))
      (when (buffer-live-p buf)
        (with-current-buffer buf
          (when (eql nnus-summary-view vid)
            (setq nnus-summary-status nil)
            (nnus-summary-repaint-header))))
      (message "%s failed: %s" label msg))))

;;;###autoload
(defun nnus-summary-move-article (&optional n to-group)
  "Move Process/Prefix target articles to TO-GROUP (`B m').
Prefix argument N follows Gnus Process/Prefix rules (positive moves
N next articles, negative moves N previous, nil uses `#` process
marks or current article).  Dispatches `article.move' asynchronously
without blocking Emacs; read-only NNTP and Feed sources are rejected."
  (interactive
   (list current-prefix-arg
         (nnus-summary--read-target-group "Move article to")))
  (nnus-summary--transfer-articles "article.move" "moved" to-group n))

;;;###autoload
(defun nnus-summary-copy-article (&optional n to-group)
  "Copy Process/Prefix target articles to TO-GROUP (`B c').
Prefix argument N follows Gnus Process/Prefix rules (positive copies
N next articles, negative copies N previous, nil uses `#` process
marks or current article).  Dispatches `article.copy' asynchronously
without blocking Emacs."
  (interactive
   (list current-prefix-arg
         (nnus-summary--read-target-group "Copy article to")))
  (nnus-summary--transfer-articles "article.copy" "copied" to-group n))

;;;###autoload
(defun nnus-summary-crosspost-article (&optional n to-group)
  "Crosspost Process/Prefix target articles into TO-GROUP (`B B').
Prefix argument N follows Gnus Process/Prefix rules.  Adds the target
articles to TO-GROUP sharing the same canonical article record and
delivers asynchronously via `article.copy' without blocking Emacs."
  (interactive
   (list current-prefix-arg
         (nnus-summary--read-target-group "Crosspost article to")))
  (nnus-summary--transfer-articles
   "article.copy" "crossposted" to-group n '(:crosspost t)))

;;;###autoload
(defun nnus-summary-delete-article (&optional n)
  "Delete Process/Prefix target articles in a writable group (`B DEL').
Prefix argument N follows Gnus Process/Prefix rules (positive deletes
N next articles, negative deletes N previous, nil uses `#` process
marks or current article).  Prompts for confirmation unless
`nnus-expert-user' is non-nil and dispatches `article.delete'
asynchronously without blocking Emacs."
  (interactive "P")
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((targets (nnus-summary-work-targets n))
         (used-process (and (plist-get targets :process)
                            (> nnus-summary-process-count 0)))
         (buf (current-buffer))
         (vid nnus-summary-view)
         (gname nnus-summary-group-name))
    (when (or nnus-expert-user
              (not (called-interactively-p 'interactive))
              (yes-or-no-p
               (format "Delete target article(s) in `%s'? " gname)))
      (when (use-region-p)
        (deactivate-mark))
      (setq nnus-summary-status "deleting...")
      (nnus-summary-repaint-header)
      (nnus-ipc-call-async
       "article.delete"
       (list :view vid
             :targets targets
             :clear_process t
             :sync :false)
       (lambda (res _blob)
         (let ((cnt (or (plist-get res :deleted) 0))
               (queued (or (plist-get res :queued_oplog) 0)))
           (when (buffer-live-p buf)
             (with-current-buffer buf
               (when (eql nnus-summary-view vid)
                 (when used-process
                   (nnus-summary--clear-local-process-marks))
                 (nnus-summary--sync-after-mutation buf vid))))
           (message "Deleted %d article%s%s"
                    cnt (if (= cnt 1) "" "s")
                    (if (> queued 0)
                        (format " (%d queued for background sync)"
                                queued)
                      ""))))
       (nnus-summary--rpc-error-cb buf vid "Delete")))))

;;;###autoload
(defun nnus-summary-import-article (file)
  "Import an RFC 5322 FILE into the current writable group (`B i').
Dispatches `article.copy' with `:import_file' asynchronously without
blocking Emacs and refreshes `*nnus-summary*' when the import lands."
  (interactive "fImport RFC 5322 file: ")
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let ((path (expand-file-name file))
        (buf (current-buffer))
        (vid nnus-summary-view)
        (gid nnus-summary-gid)
        (gname nnus-summary-group-name))
    (unless (file-regular-p path)
      (user-error "Not a regular file: %s" path))
    (setq nnus-summary-status "importing...")
    (nnus-summary-repaint-header)
    (nnus-ipc-call-async
     "article.copy"
     (list :view vid
           :group_id gid
           :import_file path
           :sync :false)
     (lambda (res _blob)
       (let ((aid (plist-get res :imported_article_id)))
         (nnus-summary--sync-after-mutation buf vid aid)
         (message "Imported `%s' into `%s'"
                  (file-name-nondirectory path) gname)))
     (nnus-summary--rpc-error-cb buf vid "Import"))))

(defun nnus-summary--submit-created-blob (buf vid gid gname raw-text)
  "Encode RAW-TEXT as unibyte UTF-8 and submit `B I' to GID in BUF.
VID is the Summary view ID and GNAME is the display group name."
  (let* ((norm (replace-regexp-in-string
                "\r?\n" "\r\n" raw-text t t))
         (blob (encode-coding-string norm 'utf-8-unix)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (when (eql nnus-summary-view vid)
          (setq nnus-summary-status "creating article...")
          (nnus-summary-repaint-header))))
    (nnus-ipc-call-async
     "article.copy"
     (list :view vid :group_id gid :sync :false)
     (lambda (res _blob)
       (let ((aid (plist-get res :imported_article_id)))
         (nnus-summary--sync-after-mutation buf vid aid)
         (message "Created article in `%s'" gname)))
     (nnus-summary--rpc-error-cb buf vid "Create article")
     blob)))

(defun nnus-summary-create-submit ()
  "Submit the temporary `B I' article buffer asynchronously."
  (interactive)
  (let ((ctx nnus-summary--create-ctx)
        (raw (buffer-substring-no-properties (point-min) (point-max))))
    (unless ctx
      (user-error "No target group associated with this buffer"))
    (when (string-empty-p (string-trim raw))
      (user-error "Article buffer is empty"))
    (let ((sbuf (plist-get ctx :buf))
          (vid (plist-get ctx :view))
          (gid (plist-get ctx :gid))
          (gname (plist-get ctx :group)))
      (kill-buffer (current-buffer))
      (nnus-summary--submit-created-blob sbuf vid gid gname raw))))

(defun nnus-summary-create-cancel ()
  "Cancel temporary `B I' article creation and kill the buffer."
  (interactive)
  (kill-buffer (current-buffer))
  (message "Cancelled article creation"))

(defvar-keymap nnus-summary-create-mode-map
  :doc "Keymap for `nnus-summary-create-mode' (`B I' compose buffer)."
  "C-c C-c" #'nnus-summary-create-submit
  "C-c C-k" #'nnus-summary-create-cancel)

(define-derived-mode nnus-summary-create-mode text-mode "nnus-Create"
  "Lightweight major mode for creating a raw RFC 5322 article (`B I').
Use \\<nnus-summary-create-mode-map>\\[nnus-summary-create-submit] to
submit the message asynchronously to the target writable group, or
\\[nnus-summary-create-cancel] to abort.")

;;;###autoload
(defun nnus-summary-create-article (&optional raw-text)
  "Create a new RFC 5322 article in the current writable group (`B I').
Interactively opens `*nnus-create-article*' in
`nnus-summary-create-mode', where
\\<nnus-summary-create-mode-map>\\[nnus-summary-create-submit] submits
via asynchronous `article.copy' without blocking Emacs and
\\[nnus-summary-create-cancel] cancels.  When RAW-TEXT is passed
programmatically, submits RAW-TEXT directly as an asynchronous unibyte
blob."
  (interactive)
  (unless nnus-summary-gid
    (user-error "No active summary group"))
  (let ((sbuf (current-buffer))
        (vid nnus-summary-view)
        (gid nnus-summary-gid)
        (gname nnus-summary-group-name))
    (if (stringp raw-text)
        (nnus-summary--submit-created-blob
         sbuf vid gid gname raw-text)
      (let ((cbuf (get-buffer-create "*nnus-create-article*"))
            (from (format "%s <%s>"
                          (or user-full-name "User")
                          (or user-mail-address "user@localhost")))
            (date (format-time-string
                   "%a, %d %b %Y %H:%M:%S %z")))
        (with-current-buffer cbuf
          (erase-buffer)
          (nnus-summary-create-mode)
          (setq nnus-summary--create-ctx
                (list :buf sbuf :view vid :gid gid :group gname))
          (insert (format "From: %s\nSubject: " from))
          (let ((subj-pt (point)))
            (insert (format "\nDate: %s\n\n" date))
            (goto-char subj-pt)))
        (pop-to-buffer cbuf)
        (message
         "Compose article for `%s'; C-c C-c to submit, C-c C-k to cancel"
         gname)))))

(provide 'nnus-summary-ops)
;;; nnus-summary-ops.el ends here
