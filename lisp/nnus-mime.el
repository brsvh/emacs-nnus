;;; nnus-mime.el --- MIME parts, buttons, and saving for nnus -*- lexical-binding: t; -*-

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

;; MIME part commands (`K *', `b', MIME button keymap), charset
;; completion, external viewer launching, asynchronous shell piping,
;; and batch article/part saving for `nnus'.  Article display state is
;; accessed through `nnus-mime-article-backend' registered by
;; `nnus-article.el', and saved-mark updates are reported through
;; `nnus-mime-saved-functions' so this module has no dependency on
;; `nnus-article' or `nnus-summary'.

;;; Code:

(require 'browse-url)
(require 'button)
(require 'cl-lib)
(require 'mailcap)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)

;;;; Custom options

(defcustom nnus-mime-save-directory nil
  "Default directory when saving articles or MIME parts.
When nil, default to the current `default-directory'."
  :type '(choice (const :tag "Current directory" nil)
                 directory)
  :group 'nnus-mime)

(defcustom nnus-mime-external-viewer nil
  "Optional external viewer command for MIME parts (`K e').
When nil, look up `mailcap-mime-info' and fall back to `xdg-open'."
  :type '(choice (const :tag "Auto-detect viewer" nil)
                 string)
  :group 'nnus-mime)

;;;; Hooks and extension contracts

(defvar nnus-mime-saved-functions nil
  "Abnormal hook run after saving an article or MIME part.
Each function is called with `(SUMMARY-BUF AID RESULT)' when
`article.part' reports a saved-mark update.")

(defvar nnus-mime-article-backend nil
  "Plist of callbacks registered by `nnus-article' for MIME commands.
Supported keys are `:context', `:inlined-p', `:set-inlined', and
`:toggle-collapsed'.")

(defvar nnus-mime-common-charsets
  '("utf-8" "gbk" "gb18030" "big5" "iso-8859-1"
    "windows-1252" "shift_jis" "euc-jp" "euc-kr" "koi8-r")
  "Common IANA MIME charsets offered when overriding decoding.")

(defvar nnus-mime-common-types
  '("text/plain" "text/html" "text/x-diff" "text/x-patch"
    "text/markdown" "application/json" "application/xml"
    "application/pdf" "application/octet-stream"
    "image/png" "image/jpeg" "image/gif" "image/webp")
  "Common MIME media types offered for part type reinterpretation.")

;;;; Charset, filename, and payload helpers

(defun nnus-mime-charset-completion-table ()
  "Return a completion table for IANA MIME charset names.
Declares explicit `nnus-mime-charset' metadata so minibuffer
annotators do not mistake IANA labels for MULE charset symbols."
  (lambda (string pred action)
    (if (eq action 'metadata)
        '(metadata (category . nnus-mime-charset))
      (complete-with-action
       action nnus-mime-common-charsets string pred))))

(defun nnus-mime-read-charset (prompt)
  "Read an IANA MIME charset name from the minibuffer with PROMPT."
  (completing-read
   prompt (nnus-mime-charset-completion-table) nil nil))

(defun nnus-mime-sanitize-filename (name)
  "Sanitize attachment filename NAME to a safe single basename."
  (let* ((base (file-name-nondirectory (or name "")))
         (clean (replace-regexp-in-string
                 "[^[:alnum:]._+-]" "_" base)))
    (if (or (string-empty-p clean)
            (member clean '("." "..")))
        "part.bin"
      clean)))

(defun nnus-mime-default-part-filename (aid part)
  "Compute a safe default filename for AID and MIME PART plist."
  (let ((name (plist-get part :name))
        (pid (or (plist-get part :id) 1))
        (mime (or (plist-get part :mime) "application/octet-stream")))
    (if (and (stringp name) (not (string-empty-p name)))
        (nnus-mime-sanitize-filename name)
      (let ((ext (pcase mime
                   ("text/plain" "txt")
                   ("text/html" "html")
                   ((or "text/x-diff" "text/x-patch") "patch")
                   ("application/pdf" "pdf")
                   ("application/json" "json")
                   ("image/png" "png")
                   ((or "image/jpeg" "image/jpg") "jpg")
                   ("image/gif" "gif")
                   (_ "bin"))))
        (format "article-%d-part-%d.%s" aid pid ext)))))

(defun nnus-mime-unique-path (dir name)
  "Return a non-colliding file path for NAME inside DIR."
  (let* ((cand (expand-file-name name dir))
         (stem (file-name-sans-extension name))
         (ext (file-name-extension name t))
         (n 2))
    (while (file-exists-p cand)
      (setq cand (expand-file-name
                  (format "%s-%d%s" stem n (or ext ""))
                  dir)
            n (1+ n)))
    cand))

(defun nnus-mime-notify-saved (sum aid res)
  "Notify hooks when `article.part' RES updates saved marks.
Runs `nnus-mime-saved-functions' with SUM, AID, and RES."
  (when (and (buffer-live-p sum)
             (or (eq (plist-get res :saved_marked) t)
                 (integerp (plist-get res :mflags))))
    (run-hook-with-args 'nnus-mime-saved-functions sum aid res)))

(defun nnus-mime--read-unibyte-file (file)
  "Read raw unibyte bytes from staged FILE."
  (with-temp-buffer
    (set-buffer-multibyte nil)
    (insert-file-contents-literally file)
    (buffer-string)))

(defun nnus-mime-reply-bytes (reply)
  "Extract `(KIND . PAYLOAD)' from `article.part' REPLY.
KIND is `notice' (with UTF-8 text PAYLOAD) or `bytes' (unibyte string)."
  (let* ((res (car reply))
         (blob (cdr reply))
         (mode (plist-get res :mode))
         (file (plist-get res :file)))
    (cond
     ((equal mode "notice")
      (cons 'notice
            (decode-coding-string (or blob "") 'utf-8-unix)))
     ((and (equal mode "stage")
           (stringp file)
           (file-readable-p file))
      (cons 'bytes (nnus-mime--read-unibyte-file file)))
     (t
      (cons 'bytes (or blob ""))))))

(defun nnus-mime-fetch-embed-html
    (aid part-id allow-remote on-ok &optional on-err repair-multipart)
  "Fetch sanitized embedded HTML for AID and PART-ID asynchronously.
ALLOW-REMOTE controls whether non-tracking remote images are permitted
for this single fetch.  Calls ON-OK with a payload plist containing
`:mode', `:file', `:html', `:notice', `:bytes', and `:degraded', or
ON-ERR with the daemon error plist on failure.  Optional
REPAIR-MULTIPART forwards broken-multipart repair."
  (let ((params (list :article_id aid
                      :op "embed-html"
                      :allow_remote_images (if allow-remote t :false)
                      :fetch t)))
    (when (integerp part-id)
      (setq params (plist-put params :part part-id)))
    (when repair-multipart
      (setq params (plist-put params :repair_multipart t)))
    (nnus-ipc-call-async
     "article.part" params
     (lambda (res blob)
       (let* ((mode (or (plist-get res :mode) "blob"))
              (file (plist-get res :file))
              (got (nnus-mime-reply-bytes (cons res blob)))
              (notice-p (eq (car got) 'notice))
              (html (unless notice-p
                      (decode-coding-string (cdr got) 'utf-8-unix)))
              (notice (and notice-p (cdr got))))
         (funcall on-ok
                  (list :mode mode
                        :file file
                        :html html
                        :notice notice
                        :bytes (or (plist-get res :bytes) 0)
                        :degraded (eq (plist-get res :degraded) t)))))
     on-err)))

(defun nnus-mime-text-p (mime)
  "Return non-nil when MIME is normally viewable as inline text."
  (let ((m (downcase (or mime ""))))
    (or (string-prefix-p "text/" m)
        (string-prefix-p "message/" m)
        (member m '("application/json" "application/xml"
                    "application/javascript" "application/x-sh"
                    "application/pgp-signature"
                    "application/pgp-keys")))))

(defun nnus-mime-pipe-bytes-to-command (bytes command &optional out)
  "Pipe unibyte BYTES asynchronously into shell COMMAND.
Output is collected in OUT buffer (default `*Shell Command Output*').
Returns the live child process without blocking Emacs."
  (let* ((out-name (or out "*Shell Command Output*"))
         (out-buf (get-buffer-create out-name))
         (proc nil))
    (with-current-buffer out-buf
      (let ((inhibit-read-only t))
        (erase-buffer)))
    (setq proc
          (make-process
           :name "nnus-pipe"
           :buffer out-buf
           :command (list shell-file-name shell-command-switch command)
           :coding '(utf-8-unix . binary)
           :connection-type 'pipe
           :noquery t
           :sentinel
           (lambda (p _event)
             (when (memq (process-status p) '(exit signal))
               (let ((code (process-exit-status p)))
                 (when (buffer-live-p out-buf)
                   (with-current-buffer out-buf
                     (goto-char (point-min))
                     (if (> (buffer-size) 0)
                         (display-buffer out-buf)
                       (message "Command `%s' finished (exit %s)"
                                command code)))))))))
    (when (process-live-p proc)
      (process-send-string proc bytes)
      (process-send-eof proc))
    proc))

;;;; Batch article and MIME part saving/piping

(defun nnus-mime--save-articles-async
    (buf view gid aids idx format append final total-bytes first)
  "Asynchronously save AIDS from IDX into FINAL using FORMAT.
BUF, VIEW, and GID supply Summary context; APPEND, TOTAL-BYTES, and
FIRST track batch append behavior and cumulative byte counts."
  (if (>= idx (length aids))
      (message "Saved %d article%s to %s (%d bytes)"
               (length aids) (if (= (length aids) 1) "" "s")
               final total-bytes)
    (let* ((aid (aref aids idx))
           (eff-append (or append (not first)))
           (params (list :article_id aid
                         :op "save"
                         :format format
                         :dest final
                         :append (if eff-append t :false)
                         :mark_saved t
                         :fetch t)))
      (when view
        (setq params (plist-put params :view view)))
      (when gid
        (setq params (plist-put params :group_id gid)))
      (nnus-ipc-call-async
       "article.part" params
       (lambda (res _blob)
         (nnus-mime-notify-saved buf aid res)
         (nnus-mime--save-articles-async
          buf view gid aids (1+ idx) format append final
          (+ total-bytes (or (plist-get res :bytes) 0))
          nil))
       (lambda (err)
         (message "nnus: save failed for article %d: %s"
                  aid (or (plist-get err :msg)
                          (plist-get err :code)
                          "error")))))))

(defun nnus-mime-save-articles
    (buf view gid aids format append final all-fetched-p)
  "Save vector AIDS to FINAL in FORMAT for Summary BUF, VIEW, and GID.
When APPEND is non-nil, append all articles; otherwise overwrite on
the first article and append the rest.  Uses non-blocking background
saving when ALL-FETCHED-P is nil and remote policy does not wait."
  (let ((do-async
         (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                        (nnus-ipc-should-wait-p t nil)))
              (not all-fetched-p))))
    (if do-async
        (progn
          (message "Saving %d article%s to %s in background..."
                   (length aids) (if (= (length aids) 1) "" "s")
                   final)
          (nnus-mime--save-articles-async
           buf view gid aids 0 format append final 0 t)
          final)
      (let ((total-bytes 0)
            (first t))
        (seq-doseq (aid aids)
          (let* ((eff-append (or append (not first)))
                 (params (list :article_id aid
                               :op "save"
                               :format format
                               :dest final
                               :append (if eff-append t :false)
                               :mark_saved t
                               :fetch t)))
            (when view
              (setq params (plist-put params :view view)))
            (when gid
              (setq params (plist-put params :group_id gid)))
            (let* ((reply (nnus-ipc-call "article.part" params))
                   (res (car reply)))
              (setq total-bytes (+ total-bytes
                                   (or (plist-get res :bytes) 0))
                    first nil)
              (nnus-mime-notify-saved buf aid res))))
        (message "Saved %d article%s to %s (%d bytes)"
                 (length aids) (if (= (length aids) 1) "" "s")
                 final total-bytes)
        final))))

(defun nnus-mime--pipe-articles-async (aids idx fmt cmd chunks)
  "Fetch AIDS asynchronously from IDX in FMT and pipe CHUNKS to CMD."
  (if (>= idx (length aids))
      (let ((payload (apply #'concat (nreverse chunks))))
        (nnus-mime-pipe-bytes-to-command payload cmd))
    (let ((aid (aref aids idx)))
      (nnus-ipc-call-async
       "article.part"
       (list :article_id aid :op "pipe" :format fmt :fetch t)
       (lambda (res blob)
         (let ((got (nnus-mime-reply-bytes (cons res blob))))
           (if (eq (car got) 'notice)
               (message "%s" (cdr got))
             (nnus-mime--pipe-articles-async
              aids (1+ idx) fmt cmd (cons (cdr got) chunks)))))
       (lambda (err)
         (message "nnus: pipe fetch failed for article %d: %s"
                  aid (or (plist-get err :msg)
                          (plist-get err :code)
                          "error")))))))

(defun nnus-mime-pipe-articles (aids fmt cmd all-fetched-p)
  "Pipe vector AIDS in format FMT to shell CMD.
Uses asynchronous fetching when ALL-FETCHED-P is nil and remote policy
does not block."
  (let ((do-async
         (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                        (nnus-ipc-should-wait-p t nil)))
              (not all-fetched-p))))
    (if do-async
        (progn
          (message "Fetching %d article%s for pipe in background..."
                   (length aids) (if (= (length aids) 1) "" "s"))
          (nnus-mime--pipe-articles-async aids 0 fmt cmd nil)
          'pending)
      (let ((chunks nil))
        (seq-doseq (aid aids)
          (let* ((reply (nnus-ipc-call
                         "article.part"
                         (list :article_id aid
                               :op "pipe"
                               :format fmt
                               :fetch t)))
                 (got (nnus-mime-reply-bytes reply)))
            (when (eq (car got) 'notice)
              (user-error "%s" (cdr got)))
            (push (cdr got) chunks)))
        (let ((payload (apply #'concat (nreverse chunks))))
          (nnus-mime-pipe-bytes-to-command payload cmd))))))

(defun nnus-mime--save-matched-parts-async
    (buf view gid aid parts target-dir on-done &optional count)
  "Asynchronously save PARTS of AID into TARGET-DIR for BUF/VIEW/GID.
Invokes ON-DONE with accumulated saved COUNT when finished."
  (let ((acc (or count 0)))
    (if (null parts)
        (funcall on-done acc)
      (let* ((part (car parts))
             (pid (plist-get part :id))
             (fname (nnus-mime-default-part-filename aid part))
             (dest (nnus-mime-unique-path target-dir fname))
             (params (list :article_id aid
                           :part pid
                           :op "save"
                           :format "part"
                           :dest dest
                           :append :false
                           :mark_saved t
                           :fetch t)))
        (when view
          (setq params (plist-put params :view view)))
        (when gid
          (setq params (plist-put params :group_id gid)))
        (nnus-ipc-call-async
         "article.part" params
         (lambda (sres _blob)
           (nnus-mime-notify-saved buf aid sres)
           (nnus-mime--save-matched-parts-async
            buf view gid aid (cdr parts) target-dir on-done (1+ acc)))
         (lambda (_err)
           (nnus-mime--save-matched-parts-async
            buf view gid aid (cdr parts) target-dir on-done acc)))))))

(defun nnus-mime--save-parts-queue-async
    (buf view gid aids idx rx reverse target-dir saved)
  "Asynchronously scan AIDS from IDX and save matching MIME parts.
BUF, VIEW, and GID supply Summary context; RX, REVERSE, TARGET-DIR,
and SAVED track matching criteria and totals."
  (if (>= idx (length aids))
      (message "Saved %d MIME part%s matching %s into %s"
               saved (if (= saved 1) "" "s") rx target-dir)
    (let ((aid (aref aids idx)))
      (nnus-ipc-call-async
       "article.get"
       (list :article_id aid :headers "standard" :select :false :fetch t)
       (lambda (res _blob)
         (let ((parts (or (plist-get res :parts) []))
               (matches nil))
           (seq-doseq (part parts)
             (let* ((mime (or (plist-get part :mime) ""))
                    (pid (plist-get part :id))
                    (ok (if reverse
                            (not (string-match-p rx mime))
                          (string-match-p rx mime))))
               (when (and pid ok)
                 (push part matches))))
           (nnus-mime--save-matched-parts-async
            buf view gid aid (nreverse matches) target-dir
            (lambda (n)
              (nnus-mime--save-parts-queue-async
               buf view gid aids (1+ idx) rx reverse target-dir
               (+ saved n))))))
       (lambda (err)
         (message "nnus: part scan failed for article %d: %s"
                  aid (or (plist-get err :msg)
                          (plist-get err :code)
                          "error"))
         (nnus-mime--save-parts-queue-async
          buf view gid aids (1+ idx) rx reverse target-dir saved))))))

(defun nnus-mime-save-matching-parts
    (buf view gid aids rx reverse target-dir all-fetched-p)
  "Save MIME parts matching RX across AIDS into TARGET-DIR.
BUF, VIEW, and GID supply Summary context.  When REVERSE is non-nil,
save parts not matching RX.  Runs asynchronously when ALL-FETCHED-P
is nil and remote wait policy does not block."
  (unless (file-directory-p target-dir)
    (make-directory target-dir t))
  (let ((do-async
         (and (not (and (fboundp 'nnus-ipc-should-wait-p)
                        (nnus-ipc-should-wait-p t nil)))
              (not all-fetched-p))))
    (if do-async
        (progn
          (message "Saving MIME parts matching %s in background..." rx)
          (nnus-mime--save-parts-queue-async
           buf view gid aids 0 rx reverse target-dir 0)
          'pending)
      (let ((saved 0))
        (seq-doseq (aid aids)
          (let* ((reply (nnus-ipc-call
                         "article.get"
                         (list :article_id aid
                               :headers "standard"
                               :select :false
                               :fetch t)))
                 (parts (or (plist-get (car reply) :parts) [])))
            (seq-doseq (part parts)
              (let* ((mime (or (plist-get part :mime) ""))
                     (pid (plist-get part :id))
                     (matched (if reverse
                                  (not (string-match-p rx mime))
                                (string-match-p rx mime))))
                (when (and pid matched)
                  (let* ((fname (nnus-mime-default-part-filename
                                 aid part))
                         (dest (nnus-mime-unique-path
                                target-dir fname))
                         (params (list :article_id aid
                                       :part pid
                                       :op "save"
                                       :format "part"
                                       :dest dest
                                       :append :false
                                       :mark_saved t
                                       :fetch t)))
                    (when view
                      (setq params (plist-put params :view view)))
                    (when gid
                      (setq params (plist-put params :group_id gid)))
                    (let ((sreply (nnus-ipc-call
                                   "article.part" params)))
                      (nnus-mime-notify-saved buf aid (car sreply))
                      (setq saved (1+ saved)))))))))
        (message "Saved %d MIME part%s matching %s into %s"
                 saved (if (= saved 1) "" "s") rx target-dir)
        saved))))

;;;; Single-part RPC and viewer helpers

(defun nnus-mime--backend-call (key &rest args)
  "Invoke callback KEY on `nnus-mime-article-backend' with ARGS."
  (let ((fn (plist-get nnus-mime-article-backend key)))
    (unless (functionp fn)
      (user-error "Article viewer backend is not loaded"))
    (apply fn args)))

(defun nnus-mime--ensure-part-context (&optional part-num)
  "Return article/part context plist for PART-NUM (or current part)."
  (nnus-mime--backend-call :context part-num t))

(defun nnus-mime--article-context ()
  "Return article context plist without selecting a specific part."
  (nnus-mime--backend-call :context :none nil))

(defun nnus-mime--call-part-rpc (ctx op &rest extra)
  "Invoke `article.part' for CTX with operation OP and EXTRA params.
Returns `(RESULT . BLOB)' and notifies `nnus-mime-saved-functions'."
  (let* ((sum (plist-get ctx :summary))
         (aid (plist-get ctx :aid))
         (view (plist-get ctx :view))
         (gid (plist-get ctx :group))
         (wash (plist-get ctx :wash))
         (pref (plist-get ctx :prefer))
         (params (list :article_id aid :op op :fetch t)))
    (when view
      (setq params (plist-put params :view view)))
    (when gid
      (setq params (plist-put params :group_id gid)))
    (when pref
      (setq params (plist-put params :prefer pref)))
    (when (eq (plist-get wash :view_all_parts) t)
      (setq params (plist-put params :view_all_parts t)))
    (when (eq (plist-get wash :repair_multipart) t)
      (setq params (plist-put params :repair_multipart t)))
    (let ((tail extra))
      (while tail
        (setq params (plist-put params (car tail) (cadr tail)))
        (setq tail (cddr tail))))
    (let* ((reply (nnus-ipc-call "article.part" params))
           (res (car reply)))
      (nnus-mime-notify-saved sum aid res)
      reply)))

(defun nnus-mime--save-part-internal (ctx part &optional dest)
  "Save MIME PART in CTX to DEST (prompting when nil) via `article.part'."
  (let* ((aid (plist-get ctx :aid))
         (pid (plist-get part :id))
         (def-dir (or nnus-mime-save-directory default-directory))
         (def-name (nnus-mime-default-part-filename aid part))
         (target
          (or dest
              (read-file-name
               (format "Save MIME part #%d to: " pid)
               (file-name-as-directory def-dir)
               (expand-file-name def-name def-dir)
               nil def-name)))
         (expanded (expand-file-name target))
         (final (if (file-directory-p expanded)
                    (expand-file-name def-name expanded)
                  expanded))
         (reply (nnus-mime--call-part-rpc
                 ctx "save"
                 :part pid
                 :format "part"
                 :dest final
                 :append :false
                 :mark_saved t))
         (res (car reply)))
    (message "Saved MIME part #%d to %s (%d bytes)"
             pid final (or (plist-get res :bytes) 0))
    res))

(defun nnus-mime--inline-part-internal
    (ctx part &optional op extra-key extra-val force-show)
  "Toggle or render MIME PART in CTX inline in `*nnus-article*'.
OP defaults to \"inline\"; optional EXTRA-KEY/EXTRA-VAL pass `:mime'
or `:charset'.  When FORCE-SHOW is nil and PART is already inlined,
collapse it."
  (let* ((abuf (plist-get ctx :article))
         (pid (plist-get part :id))
         (already (nnus-mime--backend-call :inlined-p abuf pid)))
    (if (and already (not force-show))
        (progn
          (nnus-mime--backend-call :set-inlined abuf pid nil)
          (message "Hid inlined MIME part #%d" pid)
          nil)
      (let* ((rpc-args (append (list :part pid)
                               (when extra-key
                                 (list extra-key extra-val))))
             (reply (apply #'nnus-mime--call-part-rpc
                           ctx (or op "inline") rpc-args))
             (res (car reply))
             (got (nnus-mime-reply-bytes reply))
             (notice-p (eq (car got) 'notice))
             (text (if notice-p
                       (cdr got)
                     (decode-coding-string (cdr got) 'utf-8-unix)))
             (mime (or (plist-get res :mime)
                       (plist-get part :mime)
                       "text/plain"))
             (bytes (or (plist-get res :bytes) (string-bytes text))))
        (nnus-mime--backend-call
         :set-inlined abuf pid
         (list :text text :mime mime :bytes bytes :notice-p notice-p))
        (if notice-p
            (message "%s" text)
          (message "Inlined MIME part #%d (%s, %d bytes)"
                   pid mime bytes))
        res))))

(defun nnus-mime--copy-part-internal (ctx part)
  "Copy MIME PART in CTX into a dedicated buffer and display it."
  (let* ((aid (plist-get ctx :aid))
         (pid (plist-get part :id))
         (reply (nnus-mime--call-part-rpc ctx "view" :part pid))
         (res (car reply))
         (got (nnus-mime-reply-bytes reply))
         (mime (or (plist-get res :mime)
                   (plist-get part :mime)
                   "application/octet-stream")))
    (when (eq (car got) 'notice)
      (user-error "%s" (cdr got)))
    (let* ((name (or (plist-get part :name)
                     (format "nnus-part-%d-%d" aid pid)))
           (buf (generate-new-buffer (format "*nnus-part: %s*" name)))
           (raw (cdr got)))
      (with-current-buffer buf
        (if (nnus-mime-text-p mime)
            (insert (decode-coding-string raw 'utf-8-unix))
          (set-buffer-multibyte nil)
          (insert raw))
        (goto-char (point-min)))
      (pop-to-buffer buf)
      (message "Copied MIME part #%d (%s) to %s"
               pid mime (buffer-name buf))
      buf)))

(defun nnus-mime--pipe-part-internal (ctx part &optional command)
  "Pipe MIME PART in CTX into shell COMMAND."
  (let* ((pid (plist-get part :id))
         (cmd (or command
                  (read-shell-command
                   (format "Shell command on part #%d: " pid))))
         (reply (nnus-mime--call-part-rpc ctx "pipe" :part pid))
         (got (nnus-mime-reply-bytes reply)))
    (when (string-empty-p (string-trim cmd))
      (user-error "Shell command must not be empty"))
    (when (eq (car got) 'notice)
      (user-error "%s" (cdr got)))
    (nnus-mime-pipe-bytes-to-command (cdr got) cmd)))

(defun nnus-mime--resolve-external-viewer (mime)
  "Return viewer command string for MIME, or \"xdg-open\" fallback."
  (or nnus-mime-external-viewer
      (let ((info (and (fboundp 'mailcap-mime-info)
                       (ignore-errors (mailcap-mime-info mime)))))
        (if (stringp info) info "xdg-open"))))

(defun nnus-mime--launch-viewer (viewer file)
  "Launch external VIEWER command asynchronously on staged FILE."
  (if (string-match-p "%s" viewer)
      (let ((cmd (replace-regexp-in-string
                  "%s" (shell-quote-argument file) viewer t t)))
        (start-process-shell-command "nnus-mime-viewer" nil cmd))
    (let ((parts (split-string-and-unquote viewer)))
      (apply #'start-process
             "nnus-mime-viewer" nil
             (car parts) (append (cdr parts) (list file))))))

(defun nnus-mime--view-part-externally-internal
    (ctx part &optional viewer-override)
  "Stage MIME PART in CTX under tmpfs and launch external viewer.
Optional VIEWER-OVERRIDE selects the command instead of mailcap.
Refuses falling back to `/tmp' when `XDG_RUNTIME_DIR' is unavailable."
  (let* ((pid (plist-get part :id))
         (reply (nnus-mime--call-part-rpc ctx "view" :part pid))
         (res (car reply))
         (mode (plist-get res :mode))
         (file (plist-get res :file))
         (mime (or (plist-get res :mime)
                   (plist-get part :mime)
                   "application/octet-stream")))
    (cond
     ((equal mode "notice")
      (user-error "%s" (decode-coding-string (or (cdr reply) "")
                                             'utf-8-unix)))
     ((and (equal mode "stage")
           (stringp file)
           (file-readable-p file))
      (let ((viewer (or viewer-override
                        (nnus-mime--resolve-external-viewer mime))))
        (nnus-mime--launch-viewer viewer file)
        (message "Opened part #%d (%s) externally with %s"
                 pid mime viewer)))
     (t
      (user-error
       (concat "External viewer requires tmpfs staging "
               "($XDG_RUNTIME_DIR); use K o to save"))))))

(defun nnus-mime--toggle-view-part (ctx part)
  "Toggle visibility or inline rendering of MIME PART in CTX."
  (let* ((abuf (plist-get ctx :article))
         (pid (plist-get part :id))
         (kind (plist-get part :kind))
         (inlined (nnus-mime--backend-call :inlined-p abuf pid))
         (is-att (or (equal kind "attachment")
                     (and (equal kind "image")
                          (not (and (stringp (plist-get part :file))
                                    (file-readable-p
                                     (plist-get part :file))))))))
    (cond
     (inlined
      (nnus-mime--inline-part-internal ctx part))
     (is-att
      (nnus-mime--inline-part-internal ctx part "inline" nil nil t))
     (t
      (let ((collapsed (nnus-mime--backend-call
                        :toggle-collapsed abuf part)))
        (message "%s MIME part #%d"
                 (if collapsed "Hid" "Displayed")
                 pid))))))

(defun nnus-mime-button-action (button)
  "Default click/RET action for MIME part BUTTON."
  (let* ((pid (button-get button 'nnus-part-id))
         (ctx (nnus-mime--ensure-part-context pid)))
    (nnus-mime--toggle-view-part ctx (plist-get ctx :part))))

(defun nnus-mime--part-at-point ()
  "Return context plist with `:part' for the MIME button at point."
  (let* ((btn (button-at (point)))
         (pid (or (and btn (button-get btn 'nnus-part-id))
                  (get-text-property (point) 'nnus-part-id))))
    (unless pid
      (user-error "No MIME part button at point"))
    (nnus-mime--ensure-part-context pid)))

(defun nnus-mime--group-supports-strip-p ()
  "Return non-nil when the active group permits stripping MIME parts.
Read-only NNTP and archive servers never allow mutating remote posts."
  nil)

;;;; Interactive MIME button commands

;;;###autoload
(defun nnus-article-press-button ()
  "Activate the MIME or article button at point (`RET')."
  (interactive)
  (let ((btn (button-at (point))))
    (cond
     ((and btn (button-get btn 'nnus-part-id))
      (nnus-mime-button-action btn))
     (btn (push-button))
     (t (user-error "No button at point")))))

;;;###autoload
(defun nnus-article-push-button (event)
  "Activate the MIME or article button clicked by mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (with-selected-window win
        (when (integerp pos)
          (goto-char pos))
        (nnus-article-press-button)))))

;;;###autoload
(defun nnus-mime-save-part (&optional filename)
  "Save the MIME part under point to FILENAME (`o' on MIME button)."
  (interactive)
  (let ((ctx (nnus-mime--part-at-point)))
    (nnus-mime--save-part-internal
     ctx (plist-get ctx :part) filename)))

;;;###autoload
(defun nnus-mime-save-part-and-strip ()
  "Save the MIME part under point and replace it with an external body.
Refuses stripping on read-only NNTP groups."
  (interactive)
  (let ((_ctx (nnus-mime--part-at-point)))
    (unless (nnus-mime--group-supports-strip-p)
      (user-error
       "The current group does not support deleting of parts"))))

;;;###autoload
(defun nnus-mime-copy-part ()
  "Copy the MIME part under point into a new buffer (`c')."
  (interactive)
  (let ((ctx (nnus-mime--part-at-point)))
    (nnus-mime--copy-part-internal ctx (plist-get ctx :part))))

;;;###autoload
(defun nnus-mime-inline-part ()
  "Toggle inlining the MIME part under point inside Article (`i')."
  (interactive)
  (let ((ctx (nnus-mime--part-at-point)))
    (nnus-mime--inline-part-internal ctx (plist-get ctx :part))))

;;;###autoload
(defun nnus-mime-pipe-part (&optional command)
  "Pipe the MIME part under point to shell COMMAND (`|')."
  (interactive)
  (let ((ctx (nnus-mime--part-at-point)))
    (nnus-mime--pipe-part-internal
     ctx (plist-get ctx :part) command)))

;;;###autoload
(defun nnus-mime-view-part-externally ()
  "View the MIME part under point using an external viewer (`e')."
  (interactive)
  (let ((ctx (nnus-mime--part-at-point)))
    (nnus-mime--view-part-externally-internal
     ctx (plist-get ctx :part))))

;;;###autoload
(defun nnus-mime-view-part-internally ()
  "View the MIME part under point internally (`E').
Displays text parts inline; opens binary parts in a copy buffer."
  (interactive)
  (let* ((ctx (nnus-mime--part-at-point))
         (part (plist-get ctx :part))
         (mime (plist-get part :mime)))
    (if (nnus-mime-text-p mime)
        (nnus-mime--inline-part-internal ctx part "inline" nil nil t)
      (nnus-mime--copy-part-internal ctx part))))

;;;###autoload
(defun nnus-mime-view-part (&optional command)
  "Interactively choose COMMAND to view the MIME part under point (`v')."
  (interactive)
  (let* ((ctx (nnus-mime--part-at-point))
         (part (plist-get ctx :part))
         (mime (plist-get part :mime))
         (def (nnus-mime--resolve-external-viewer mime))
         (cmd (or command
                  (read-shell-command
                   (format "View part #%d with command: "
                           (plist-get part :id))
                   def))))
    (nnus-mime--view-part-externally-internal ctx part cmd)))

;;;###autoload
(defun nnus-mime-view-part-as-type (&optional mime-type)
  "View the MIME part under point reinterpreted as MIME-TYPE."
  (interactive
   (list (completing-read
          "View part as MIME type: "
          nnus-mime-common-types nil nil)))
  (let* ((ctx (nnus-mime--part-at-point))
         (ty (string-trim (or mime-type ""))))
    (when (string-empty-p ty)
      (user-error "MIME type must not be empty"))
    (nnus-mime--inline-part-internal
     ctx (plist-get ctx :part) "as-type" :mime ty t)))

;;;###autoload
(defun nnus-mime-view-part-as-charset (&optional charset)
  "View the MIME part under point decoded using CHARSET (`C')."
  (interactive
   (list (nnus-mime-read-charset "View part with charset: ")))
  (let* ((ctx (nnus-mime--part-at-point))
         (cs (string-trim (or charset ""))))
    (when (string-empty-p cs)
      (user-error "Charset must not be empty"))
    (nnus-mime--inline-part-internal
     ctx (plist-get ctx :part) "charset" :charset cs t)))

;;;###autoload
(defun nnus-mime-action-on-part (&optional action)
  "Prompt for ACTION and apply it to the MIME part under point (`.')."
  (interactive
   (list (completing-read
          "Action on MIME part: "
          '("save" "inline" "copy" "pipe" "view-internally"
            "view-externally" "view-as-type" "view-as-charset"
            "save-and-strip")
          nil t)))
  (pcase action
    ("save" (call-interactively #'nnus-mime-save-part))
    ("inline" (call-interactively #'nnus-mime-inline-part))
    ("copy" (call-interactively #'nnus-mime-copy-part))
    ("pipe" (call-interactively #'nnus-mime-pipe-part))
    ("view-internally"
     (call-interactively #'nnus-mime-view-part-internally))
    ("view-externally"
     (call-interactively #'nnus-mime-view-part-externally))
    ("view-as-type"
     (call-interactively #'nnus-mime-view-part-as-type))
    ("view-as-charset"
     (call-interactively #'nnus-mime-view-part-as-charset))
    ("save-and-strip"
     (call-interactively #'nnus-mime-save-part-and-strip))
    (_ (user-error "Unknown MIME action: %s" action))))

;;;###autoload
(defun nnus-mime-button-menu (event)
  "Pop up a context menu of MIME actions at mouse EVENT."
  (interactive "e")
  (let* ((end (event-end event))
         (win (posn-window end))
         (pos (posn-point end)))
    (when (window-live-p win)
      (select-window win)
      (when (integerp pos)
        (goto-char pos)))
    (let ((choice
           (x-popup-menu
            event
            '("MIME Part"
              ("Actions"
               ("Save part (o)" . nnus-mime-save-part)
               ("Inline / Toggle (i)" . nnus-mime-inline-part)
               ("Copy to buffer (c)" . nnus-mime-copy-part)
               ("Pipe to command (|)" . nnus-mime-pipe-part)
               ("View internally (E)" . nnus-mime-view-part-internally)
               ("View externally (e)" . nnus-mime-view-part-externally)
               ("View as type (t)" . nnus-mime-view-part-as-type)
               ("View as charset (C)" . nnus-mime-view-part-as-charset)
               ("Save and strip (C-o)"
                . nnus-mime-save-part-and-strip))))))
      (when (commandp choice)
        (call-interactively choice)))))

;;;; Numbered MIME part commands (`b`, `K *`, `W M b`)

;;;###autoload
(defun nnus-article-view-part (&optional n)
  "View or toggle MIME part N (`b', `K v', `W M b').
When N is non-nil, toggle that numbered part.  When N is nil, toggle
the part under point if on a MIME button, or toggle all attachment
parts in the displayed article."
  (interactive "P")
  (if n
      (let* ((num (prefix-numeric-value n))
             (ctx (nnus-mime--ensure-part-context num)))
        (nnus-mime--toggle-view-part ctx (plist-get ctx :part)))
    (let* ((ctx (nnus-mime--ensure-part-context nil))
           (abuf (plist-get ctx :article))
           (parts (plist-get ctx :parts))
           (atts (seq-filter
                  (lambda (p)
                    (equal (plist-get p :kind) "attachment"))
                  parts)))
      (with-current-buffer abuf
        (cond
         ((get-text-property (point) 'nnus-part-id)
          (nnus-mime--toggle-view-part ctx (plist-get ctx :part)))
         (atts
          (let ((all-inlined
                 (seq-every-p
                  (lambda (p)
                    (nnus-mime--backend-call
                     :inlined-p abuf (plist-get p :id)))
                  atts)))
            (dolist (p atts)
              (if all-inlined
                  (nnus-mime--inline-part-internal ctx p)
                (nnus-mime--inline-part-internal
                 ctx p "inline" nil nil t)))))
         (t
          (nnus-mime--toggle-view-part ctx (plist-get ctx :part))))))))

;;;###autoload
(defun nnus-article-jump-to-part (n)
  "Jump point in `*nnus-article*' to MIME part N (`K j')."
  (interactive "p")
  (let* ((ctx (nnus-mime--ensure-part-context n))
         (abuf (plist-get ctx :article))
         (pid (plist-get (plist-get ctx :part) :id))
         (awin (or (get-buffer-window abuf t)
                   (nnus-window-display-in-role abuf nil))))
    (when (window-live-p awin)
      (select-window awin))
    (with-current-buffer abuf
      (let ((pos (text-property-any
                  (point-min) (point-max) 'nnus-part-id pid)))
        (unless pos
          (user-error "MIME part #%d is not displayed" pid))
        (goto-char pos)
        (when (window-live-p awin)
          (set-window-point awin pos))
        (message "Jumped to MIME part #%d" pid)
        pos))))

;;;###autoload
(defun nnus-article-save-part (n &optional filename)
  "Save MIME part N to FILENAME (`K o')."
  (interactive "p")
  (let ((ctx (nnus-mime--ensure-part-context n)))
    (nnus-mime--save-part-internal
     ctx (plist-get ctx :part) filename)))

;;;###autoload
(defun nnus-article-save-part-and-strip (n)
  "Save MIME part N and replace it with an external body (`K O').
Refuses stripping on read-only NNTP groups."
  (interactive "p")
  (let ((_ctx (nnus-mime--ensure-part-context n)))
    (unless (nnus-mime--group-supports-strip-p)
      (user-error
       "The current group does not support deleting of parts"))))

;;;###autoload
(defun nnus-article-copy-part (n)
  "Copy MIME part N into a dedicated buffer (`K c')."
  (interactive "p")
  (let ((ctx (nnus-mime--ensure-part-context n)))
    (nnus-mime--copy-part-internal ctx (plist-get ctx :part))))

;;;###autoload
(defun nnus-article-inline-part (n)
  "Toggle inlining MIME part N inside `*nnus-article*' (`K i')."
  (interactive "p")
  (let ((ctx (nnus-mime--ensure-part-context n)))
    (nnus-mime--inline-part-internal ctx (plist-get ctx :part))))

;;;###autoload
(defun nnus-article-view-part-externally (n)
  "View MIME part N using an external viewer (`K e')."
  (interactive "p")
  (let ((ctx (nnus-mime--ensure-part-context n)))
    (nnus-mime--view-part-externally-internal
     ctx (plist-get ctx :part))))

;;;###autoload
(defun nnus-article-view-part-as-type (n &optional mime-type)
  "Choose MIME-TYPE and view MIME part N as that type (`K t')."
  (interactive
   (list (prefix-numeric-value current-prefix-arg)
         (completing-read
          "View part as MIME type: "
          nnus-mime-common-types nil nil)))
  (let* ((ctx (nnus-mime--ensure-part-context n))
         (ty (string-trim (or mime-type ""))))
    (when (string-empty-p ty)
      (user-error "MIME type must not be empty"))
    (nnus-mime--inline-part-internal
     ctx (plist-get ctx :part) "as-type" :mime ty t)))

;;;###autoload
(defun nnus-article-view-part-as-charset (n &optional charset)
  "View MIME part N decoded using explicit CHARSET (`K C')."
  (interactive
   (list (prefix-numeric-value current-prefix-arg)
         (nnus-mime-read-charset "View part with charset: ")))
  (let* ((ctx (nnus-mime--ensure-part-context n))
         (cs (string-trim (or charset ""))))
    (when (string-empty-p cs)
      (user-error "Charset must not be empty"))
    (nnus-mime--inline-part-internal
     ctx (plist-get ctx :part) "charset" :charset cs t)))

;;;###autoload
(defun nnus-article-pipe-part (n &optional command)
  "Pipe MIME part N to shell COMMAND (`K |')."
  (interactive "p")
  (let ((ctx (nnus-mime--ensure-part-context n)))
    (nnus-mime--pipe-part-internal
     ctx (plist-get ctx :part) command)))

;;;###autoload
(defun nnus-article-browse-html-article (&optional arg)
  "View `text/html' parts of this article in a WWW browser (`K H').
Stages HTML and `cid:' inline images under `$XDG_RUNTIME_DIR', never
falling back to `/tmp'.  Headers are prepended unless ARG is non-nil."
  (interactive "P")
  (let* ((ctx (nnus-mime--article-context))
         (reply
          (condition-case err
              (nnus-mime--call-part-rpc
               ctx "browse-html"
               :include_headers (if arg :false t))
            (nnus-ipc-rpc-error
             (let ((code (nth 1 err))
                   (msg (or (nth 2 err) "browse-html failed")))
               (if (equal code "not_found")
                   (user-error "No HTML part in current article")
                 (user-error "%s" msg))))))
         (res (car reply))
         (file (plist-get res :file)))
    (unless (and (stringp file) (file-readable-p file))
      (user-error "Staged HTML file unavailable"))
    (let ((url (concat "file://" file)))
      (browse-url url)
      (message "Opened staged HTML (%s)" url)
      url)))

;;;; MIME button keymap and button type

(defvar-keymap nnus-article-mime-button-map
  :doc "Keymap active when point sits on a MIME part button."
  "RET" #'nnus-article-press-button
  "<mouse-2>" #'nnus-article-push-button
  "<down-mouse-3>" #'nnus-mime-button-menu
  "." #'nnus-mime-action-on-part
  "|" #'nnus-mime-pipe-part
  "e" #'nnus-mime-view-part-externally
  "E" #'nnus-mime-view-part-internally
  "i" #'nnus-mime-inline-part
  "c" #'nnus-mime-copy-part
  "C-o" #'nnus-mime-save-part-and-strip
  "o" #'nnus-mime-save-part
  "C" #'nnus-mime-view-part-as-charset
  "t" #'nnus-mime-view-part-as-type
  "v" #'nnus-mime-view-part)

(define-button-type 'nnus-article-mime-part
  'face 'nnus-article-mime-button
  'follow-link t
  'keymap nnus-article-mime-button-map
  'action #'nnus-mime-button-action
  'help-echo
  (concat "RET: toggle; o: save; i: inline; c: copy; "
          "|: pipe; e: external; .: act"))

(provide 'nnus-mime)
;;; nnus-mime.el ends here
