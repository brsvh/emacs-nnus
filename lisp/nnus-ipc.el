;;; nnus-ipc.el --- Unix socket IPC client for nnus -*- lexical-binding: t; -*-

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

;; Fixed 18-byte hexadecimal frame codec, hardened process filter,
;; and shared persistent Unix domain socket client for `nnusd'.
;;
;; Enforces hard wire limits (`4 MiB' JSON header, `64 MiB' in-band
;; blob), prevents self-deadlock by asserting `nnus-ipc--in-filter'
;; is nil before synchronous waits, dispatches async callbacks and
;; unsolicited server events off the process filter stack via
;; `run-at-time', and manages configurable job wait policies.

;;; Code:

(require 'cl-lib)
(require 'nnus-util)
(require 'json)
(require 'seq)
(require 'subr-x)

(defconst nnus-ipc-protocol-version 1
  "Wire protocol version spoken with `nnusd'.")

(defconst nnus-ipc-max-json-bytes (* 4 1024 1024)
  "Hard wire protocol limit for JSON header payload (4 MiB).")

(defconst nnus-ipc-max-blob-bytes (* 64 1024 1024)
  "Hard wire protocol limit for in-band binary blob (64 MiB).")

(defconst nnus-ipc-stage-threshold (* 32 1024)
  "Soft threshold (32 KiB) above which `stage/' bypass is preferred.")

(defcustom nnus-ipc-socket-file nil
  "Explicit file name of the `nnusd' Unix domain socket.
When nil, resolve `$XDG_RUNTIME_DIR/nnus/nnusd.sock' if set and
absolute, falling back to `$XDG_STATE_HOME/nnus/run/nnusd.sock'
without ever using `/tmp'."
  :type '(choice (const :tag "Default XDG socket" nil)
                 (file :tag "Socket file"))
  :group 'nnus-ipc)

(defcustom nnus-ipc-auto-start nil
  "When non-nil, start `nnusd' automatically if the socket is absent.
Launches `nnus-daemon-program' in foreground mode as an external
process and waits for the Unix domain socket before handshaking."
  :type 'boolean
  :group 'nnus-ipc)

(defcustom nnus-ipc-timeout 60.0
  "Default timeout in seconds for synchronous `nnusd' RPC calls.
Applies to `nnus-ipc-request' and `nnus-ipc-call' when no explicit
timeout argument is passed; raise on slow links if using modal wait."
  :type 'number
  :set (lambda (sym val)
         (nnus-util-set-number-min sym val 0 t))
  :group 'nnus-ipc)

(defcustom nnus-ipc-remote-wait-policy 'non-blocking
  "Frontend wait behavior for background remote `nnusd' jobs.
`non-blocking' returns local cached data immediately and updates
views in place as daemon events arrive.  `wait-empty' waits for
initial data only when local cache has no rows yet.
`wait-explicit' waits (interruptibly with `C-g') for explicit
open and refresh commands to finish."
  :type '(choice
          (const :tag "Always non-blocking" non-blocking)
          (const :tag "Wait only when local cache is empty"
                 wait-empty)
          (const :tag "Wait on explicit open/refresh"
                 wait-explicit))
  :set (lambda (sym val)
         (nnus-util-set-choice
          sym val '(non-blocking wait-empty wait-explicit)))
  :group 'nnus-ipc)

(defvar nnus-ipc-event-functions nil
  "Abnormal hook run on unsolicited daemon `KIND = e' events.
Each function is called with `(TOPIC PAYLOAD)' where TOPIC is a
string such as \"group.counts\" and PAYLOAD is a decoded plist.")

(defvar nnus-ipc-disconnect-hook nil
  "Normal hook run when the shared `nnusd' IPC connection closes.")

(defvar nnus-ipc--connection nil
  "Shared persistent network process connected to `nnusd'.")

(defvar nnus-ipc--connection-socket nil
  "Socket file name associated with `nnus-ipc--connection'.")

(defvar nnus-ipc--daemon-process nil
  "Subprocess handle when `nnus-ipc-auto-start' spawned `nnusd'.")

(defvar-local nnus-ipc--rx-cursor 1
  "Buffer position of the first unconsumed byte in the rx buffer.")

(defvar-local nnus-ipc--in-filter nil
  "Non-nil while this receive buffer is draining incoming frames.")

(defvar nnus-ipc--scratch nil
  "Reusable multibyte scratch buffer for UTF-8 JSON decoding.")

(defvar nnus-ipc--session-counter 0
  "Monotonic counter for generating unique client session IDs.")

(defvar nnus-ipc--job-states (make-hash-table :test 'eql)
  "Hash table mapping completed job IDs to terminal `job.state' plists.")

(defvar nnus-ipc--job-order nil
  "FIFO list of job IDs stored in `nnus-ipc--job-states'.")

(defvar nnus-ipc--job-waiters nil
  "List of pending multi-job completion callbacks.")

(defvar nnus-ipc--dispatch-function #'nnus-ipc--default-dispatch
  "Function called for each decoded frame.
Called with `(PROC KIND MSG BUF BBEG END)' where `[BBEG, END)' in
unibyte buffer BUF holds the raw binary blob valid until return.")

(defvar nnus-ipc--protocol-error-function
  #'nnus-ipc--default-protocol-error
  "Function called as `(PROC POS)' on malformed or oversized header.")

(defun nnus-ipc-resolve-socket-file (&optional explicit)
  "Return the resolved `nnusd' Unix socket file name.
Uses EXPLICIT when non-nil, then `nnus-ipc-socket-file', then
`$XDG_RUNTIME_DIR/nnus/nnusd.sock', and finally
`$XDG_STATE_HOME/nnus/run/nnusd.sock'."
  (or explicit
      nnus-ipc-socket-file
      (let ((rt (getenv "XDG_RUNTIME_DIR")))
        (when (and rt
                   (not (string-empty-p rt))
                   (file-name-absolute-p rt))
          (expand-file-name "nnus/nnusd.sock" rt)))
      (let* ((state (getenv "XDG_STATE_HOME"))
             (base
              (if (and state
                       (not (string-empty-p state))
                       (file-name-absolute-p state))
                  state
                (expand-file-name ".local/state" "~"))))
        (expand-file-name "nnus/run/nnusd.sock" base))))

(defun nnus-ipc--make-process-buffer (&optional name)
  "Return a fresh unibyte receive buffer NAME.
NAME defaults to \" *nnus-ipc*\"."
  (let ((buf (generate-new-buffer (or name " *nnus-ipc*"))))
    (with-current-buffer buf
      (set-buffer-multibyte nil)
      (buffer-disable-undo)
      (setq nnus-ipc--rx-cursor 1
            nnus-ipc--in-filter nil))
    buf))

(defun nnus-ipc--scratch ()
  "Return the reusable multibyte JSON scratch buffer."
  (or (and (buffer-live-p nnus-ipc--scratch) nnus-ipc--scratch)
      (setq nnus-ipc--scratch
            (with-current-buffer
                (generate-new-buffer " *nnus-ipc-json*")
              (buffer-disable-undo)
              (current-buffer)))))

(defsubst nnus-ipc--hex8 (pos)
  "Parse 8 lowercase hex digits at POS, or return nil if malformed."
  (let ((s (buffer-substring-no-properties pos (+ pos 8))))
    (and (string-match-p "\\`[0-9a-f]\\{8\\}\\'" s)
         (string-to-number s 16))))

(defun nnus-ipc--parse-json (beg end)
  "Decode UTF-8 JSON object in [BEG, END) of current unibyte buffer."
  (let ((src (current-buffer))
        (dst (nnus-ipc--scratch)))
    (with-current-buffer dst
      (erase-buffer))
    (with-current-buffer src
      (decode-coding-region beg end 'utf-8-unix dst))
    (with-current-buffer dst
      (goto-char (point-min))
      (skip-chars-forward " \t\r\n")
      (unless (eq (char-after) ?{)
        (signal 'json-parse-error
                (list "IPC frame JSON must be an object" (point))))
      (let ((obj (json-parse-buffer :object-type 'plist
                                    :array-type 'array
                                    :null-object nil
                                    :false-object :false)))
        (skip-chars-forward " \t\r\n")
        (unless (eobp)
          (signal 'json-trailing-content
                  (list "trailing data in IPC JSON frame" (point))))
        obj))))

(defun nnus-ipc--drain (proc buf)
  "Dispatch every complete frame in BUF for PROC.
Caller owns the batch-tail `delete-region' cleanup."
  (let ((more t))
    (while (and more (buffer-live-p buf))
      (setq more nil)
      (with-current-buffer buf
        (let ((c nnus-ipc--rx-cursor))
          (when (>= (- (point-max) c) 18)
            (let ((jlen (nnus-ipc--hex8 c))
                  (blen (nnus-ipc--hex8 (+ c 8)))
                  (kind (char-after (+ c 16))))
              (if (not (and jlen
                            blen
                            (<= jlen nnus-ipc-max-json-bytes)
                            (<= blen nnus-ipc-max-blob-bytes)
                            (memq kind '(?q ?r ?e ?x))
                            (eq (char-after (+ c 17)) ?\n)))
                  (progn
                    (setq nnus-ipc--rx-cursor (point-max))
                    (funcall nnus-ipc--protocol-error-function proc c))
                (let* ((jbeg (+ c 18))
                       (bbeg (+ jbeg jlen))
                       (end (+ bbeg blen)))
                  (when (<= end (point-max))
                    (setq nnus-ipc--rx-cursor end
                          more t)
                    (let ((parsed-ok nil)
                          (msg nil))
                      (condition-case err
                          (setq msg (nnus-ipc--parse-json jbeg bbeg)
                                parsed-ok t)
                        (json-error
                         (message "nnus-ipc: bad JSON frame: %S" err)
                         (setq nnus-ipc--rx-cursor (point-max)
                               more nil)
                         (funcall nnus-ipc--protocol-error-function
                                  proc c)))
                      (when parsed-ok
                        (condition-case-unless-debug err
                            (funcall nnus-ipc--dispatch-function
                                     proc kind msg buf bbeg end)
                          (error
                           (message "nnus-ipc: dispatch error: %S"
                                    err)))))))))))))))

(defun nnus-ipc--filter (proc chunk)
  "Process filter for `nnusd' connection PROC receiving unibyte CHUNK."
  (let ((buf (process-buffer proc)))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (save-excursion
          (goto-char (point-max))
          (insert chunk))
        (unless nnus-ipc--in-filter
          (setq nnus-ipc--in-filter t)
          (unwind-protect
              (nnus-ipc--drain proc buf)
            (when (buffer-live-p buf)
              (with-current-buffer buf
                (when (> nnus-ipc--rx-cursor 1)
                  (delete-region 1 nnus-ipc--rx-cursor)
                  (setq nnus-ipc--rx-cursor 1))
                (setq nnus-ipc--in-filter nil)))))))))

(defun nnus-ipc--encode-frame (kind envelope &optional blob)
  "Encode KIND, ENVELOPE plist, and optional unibyte BLOB into bytes."
  (unless (memq kind '(?q ?r ?e ?x))
    (error "Invalid IPC frame kind: %S" kind))
  (let* ((raw-blob (or blob ""))
         (json-bytes
          (encode-coding-string
           (json-serialize envelope
                           :null-object nil
                           :false-object :false)
           'utf-8))
         (jlen (length json-bytes))
         (blen (length raw-blob)))
    (when (multibyte-string-p raw-blob)
      (error "IPC binary blob must be a unibyte string"))
    (when (> jlen nnus-ipc-max-json-bytes)
      (error "JSON payload (%d) exceeds 4 MiB wire limit" jlen))
    (when (> blen nnus-ipc-max-blob-bytes)
      (error "Blob payload (%d) exceeds 64 MiB wire limit" blen))
    (let ((hdr (encode-coding-string
                (format "%08x%08x%c\n" jlen blen kind)
                'us-ascii)))
      (concat hdr json-bytes raw-blob))))

(define-error 'nnus-ipc-disconnected
              "Connection to nnusd closed" 'error)

(define-error 'nnus-ipc-rpc-error
              "Daemon RPC error" 'error)

(defun nnus-ipc--invoke-async-cb (fn args label)
  "Invoke asynchronous callback FN with ARGS, logging LABEL on error."
  (condition-case-unless-debug err
      (apply fn args)
    (error
     (message "nnus-ipc: async %s error: %S" label err))))

(defun nnus-ipc--record-job-event (payload)
  "Record terminal `job.state' PAYLOAD and notify waiting callbacks."
  (let ((job (plist-get payload :job))
        (state (plist-get payload :state)))
    (when (and (integerp job)
               (member state '("done" "failed" "cancelled")))
      (unless (gethash job nnus-ipc--job-states)
        (push job nnus-ipc--job-order))
      (puthash job payload nnus-ipc--job-states)
      (when (> (hash-table-count nnus-ipc--job-states) 256)
        (let ((keep (seq-take nnus-ipc--job-order 128))
              (next (make-hash-table :test 'eql)))
          (dolist (id keep)
            (when-let* ((val (gethash id nnus-ipc--job-states)))
              (puthash id val next)))
          (setq nnus-ipc--job-states next
                nnus-ipc--job-order keep)))
      (let ((remaining nil)
            (ready nil))
        (dolist (w nnus-ipc--job-waiters)
          (let ((jobs (plist-get w :jobs))
                (res (plist-get w :results)))
            (when (memq job jobs)
              (puthash job payload res))
            (if (cl-every (lambda (id) (gethash id res)) jobs)
                (push w ready)
              (push w remaining))))
        (setq nnus-ipc--job-waiters (nreverse remaining))
        (dolist (w (nreverse ready))
          (when-let* ((cb (plist-get w :callback)))
            (run-at-time 0 nil #'nnus-ipc--invoke-async-cb
                         cb (list (plist-get w :results))
                         "job callback")))))))

(defun nnus-ipc--normalize-jobs (jobs)
  "Convert JOBS (integer, list, or vector) into a list of job IDs."
  (cond
   ((integerp jobs) (list jobs))
   ((vectorp jobs) (append jobs nil))
   ((listp jobs) (delq nil (copy-sequence jobs)))
   (t nil)))

(defun nnus-ipc-on-jobs-done (jobs callback)
  "Invoke CALLBACK off-filter once all daemon JOBS reach terminal state.
CALLBACK receives a hash table mapping each job ID to its terminal
`job.state' payload."
  (let* ((ids (nnus-ipc--normalize-jobs jobs))
         (res (make-hash-table :test 'eql)))
    (dolist (id ids)
      (when-let* ((st (gethash id nnus-ipc--job-states)))
        (puthash id st res)))
    (if (or (null ids)
            (cl-every (lambda (id) (gethash id res)) ids))
        (when (functionp callback)
          (run-at-time 0 nil #'nnus-ipc--invoke-async-cb
                       callback (list res) "job callback"))
      (push (list :jobs ids :results res :callback callback)
            nnus-ipc--job-waiters))))

(defun nnus-ipc-should-wait-p (explicit empty-p)
  "Return non-nil if `nnus-ipc-remote-wait-policy' requests waiting.
EXPLICIT is non-nil for explicit user open or refresh actions;
EMPTY-P is non-nil when the local cache has no rows yet."
  (pcase nnus-ipc-remote-wait-policy
    ('wait-explicit (and explicit t))
    ('wait-empty (and empty-p t))
    (_ nil)))

(defun nnus-ipc-wait-jobs (jobs &optional timeout label)
  "Wait interruptibly until daemon JOBS finish or TIMEOUT elapses.
Pressing `C-g' detaches cleanly without closing the IPC socket or
cancelling daemon work.  LABEL describes the operation in messages.
Returns a plist with `:status' (`done', `failed', `detached', or
`timeout'), `:results', and optional `:error'."
  (let* ((ids (nnus-ipc--normalize-jobs jobs))
         (results (make-hash-table :test 'eql))
         (proc nnus-ipc--connection)
         (buf (and proc (process-buffer proc))))
    (cond
     ((null ids)
      (list :status 'done :results results))
     ((and (buffer-live-p buf)
           (buffer-local-value 'nnus-ipc--in-filter buf))
      (list :status 'detached :results results))
     (t
      (let ((deadline (+ (float-time) (or timeout nnus-ipc-timeout)))
            (inhibit-quit nil))
        (condition-case nil
            (progn
              (while (and (< (float-time) deadline)
                          (process-live-p proc)
                          (not (cl-every
                                (lambda (id)
                                  (gethash id nnus-ipc--job-states))
                                ids)))
                (accept-process-output
                 proc
                 (max 0.01 (min 0.1 (- deadline (float-time))))))
              (let ((failed-err nil)
                    (all-done t))
                (dolist (id ids)
                  (let ((st (gethash id nnus-ipc--job-states)))
                    (if st
                        (progn
                          (puthash id st results)
                          (when (equal (plist-get st :state) "failed")
                            (setq failed-err
                                  (or (plist-get st :error)
                                      "job failed"))))
                      (setq all-done nil))))
                (cond
                 ((not all-done)
                  (message "%s continuing in background"
                           (or label "Background task"))
                  (list :status 'timeout :results results))
                 (failed-err
                  (list :status 'failed
                        :error failed-err
                        :results results))
                 (t
                  (list :status 'done :results results)))))
          (quit
           (message "%s continuing in background"
                    (or label "Background task"))
           (list :status 'detached :results results))))))))

(defun nnus-ipc--fail-pending (proc code msg)
  "Fail all pending requests on PROC with error CODE and MSG."
  (let ((pending (process-get proc 'nnus-ipc-pending))
        (err-obj (list :code code :msg msg)))
    (process-put proc 'nnus-ipc-pending nil)
    (dolist (item pending)
      (let ((state (cdr item)))
        (unless (plist-get state :done)
          (if (plist-get state :async)
              (let ((err-cb (plist-get state :error-callback)))
                (setcdr item (list :done t :async t))
                (when (functionp err-cb)
                  (run-at-time 0 nil #'nnus-ipc--invoke-async-cb
                               err-cb (list err-obj)
                               "error callback")))
            (setcdr item
                    (list :done t
                          :kind ?x
                          :msg (list :e err-obj)
                          :blob (unibyte-string)))))))))

(defun nnus-ipc--default-dispatch (proc kind msg buf bbeg end)
  "Deliver frame MSG of KIND on PROC to waiters or event hooks.
Copies raw blob `[BBEG, END)' out of BUF only when non-empty."
  (cond
   ((eq kind ?e)
    (let ((topic (plist-get msg :m))
          (payload (plist-get msg :p)))
      (when (stringp topic)
        (when (equal topic "job.state")
          (nnus-ipc--record-job-event payload))
        (run-hook-with-args 'nnus-ipc-event-functions
                            topic payload))))
   ((memq kind '(?r ?x))
    (let* ((id (plist-get msg :i))
           (pending (process-get proc 'nnus-ipc-pending))
           (entry (and id pending (assq id pending)))
           (blob (if (and entry (> end bbeg))
                     (with-current-buffer buf
                       (buffer-substring-no-properties bbeg end))
                   (unibyte-string))))
      (when entry
        (let ((state (cdr entry)))
          (if (plist-get state :async)
              (let ((cb (plist-get state :callback))
                    (err-cb (plist-get state :error-callback)))
                (process-put proc 'nnus-ipc-pending
                             (delq entry pending))
                (setcdr entry (list :done t :async t))
                (if (eq kind ?x)
                    (when (functionp err-cb)
                      (let ((err-val (plist-get msg :e)))
                        (run-at-time 0 nil
                                     #'nnus-ipc--invoke-async-cb
                                     err-cb (list err-val)
                                     "error callback")))
                  (when (functionp cb)
                    (let ((res-val (plist-get msg :r)))
                      (run-at-time 0 nil
                                   #'nnus-ipc--invoke-async-cb
                                   cb (list res-val blob)
                                   "callback")))))
            (setcdr entry
                    (list :done t :kind kind :msg msg :blob blob)))))
      (when (and (eq kind ?x) (null id) pending)
        (let ((err-obj (plist-get msg :e)))
          (nnus-ipc--fail-pending
           proc
           (or (plist-get err-obj :code) "protocol_error")
           (or (plist-get err-obj :msg) "protocol error"))))))))

(defun nnus-ipc--default-protocol-error (proc pos)
  "Handle a framing or wire-limit violation on PROC at POS."
  (nnus-ipc--fail-pending
   proc "protocol_error" (format "framing error at %d" pos))
  (when (process-live-p proc)
    (delete-process proc)))

(defun nnus-ipc--sentinel (proc _event)
  "Wake pending requests and notify hooks when PROC closes."
  (unless (process-live-p proc)
    (nnus-ipc--fail-pending
     proc "disconnected" "daemon disconnected")
    (when (eq proc nnus-ipc--connection)
      (clrhash nnus-ipc--job-states)
      (setq nnus-ipc--connection nil
            nnus-ipc--connection-socket nil
            nnus-ipc--job-order nil
            nnus-ipc--job-waiters nil)
      (run-hooks 'nnus-ipc-disconnect-hook))))

(defun nnus-ipc-request (proc method &optional params blob timeout)
  "Send RPC METHOD with PARAMS and optional unibyte BLOB on PROC.
Waits up to TIMEOUT seconds (default `nnus-ipc-timeout') and
returns a cons cell `(RESULT . REPLY-BLOB)'.  Signals an error
if called re-entrantly from inside the IPC filter or on failure."
  (let ((rx-buf (process-buffer proc)))
    (when (and (buffer-live-p rx-buf)
               (buffer-local-value 'nnus-ipc--in-filter rx-buf))
      (error
       "Synchronous `nnus-ipc-request' disallowed inside IPC filter")))
  (unless (process-live-p proc)
    (signal 'nnus-ipc-disconnected
            (list (format "Connection to nnusd closed before `%s'"
                          method))))
  (let* ((id (1+ (or (process-get proc 'nnus-ipc-next-id) 0)))
         (entry (cons id (list :done nil)))
         (deadline (+ (float-time) (or timeout nnus-ipc-timeout)))
         (env (list :i id
                    :m method
                    :p (or params (make-hash-table :test 'equal))))
         (wire (nnus-ipc--encode-frame ?q env blob)))
    (process-put proc 'nnus-ipc-next-id id)
    (process-put proc 'nnus-ipc-pending
                 (cons entry (process-get proc 'nnus-ipc-pending)))
    (unwind-protect
        (progn
          (condition-case err
              (process-send-string proc wire)
            (error
             (signal 'nnus-ipc-disconnected
                     (list (error-message-string err)))))
          (while (and (not (plist-get (cdr entry) :done))
                      (< (float-time) deadline)
                      (process-live-p proc))
            (accept-process-output
             proc (max 0.01 (min 0.2 (- deadline (float-time))))))
          (let ((res (cdr entry)))
            (unless (plist-get res :done)
              (unless (process-live-p proc)
                (signal 'nnus-ipc-disconnected
                        (list (format
                               "Daemon disconnected waiting for `%s'"
                               method))))
              (error "Timed out waiting for nnusd reply to `%s'"
                     method))
            (let ((kind (plist-get res :kind))
                  (msg (plist-get res :msg))
                  (rblob (plist-get res :blob)))
              (if (eq kind ?x)
                  (let* ((err (plist-get msg :e))
                         (code (or (plist-get err :code) "unknown"))
                         (emsg (or (plist-get err :msg)
                                   "request failed"))
                         (edata (plist-get err :data)))
                    (if (equal code "disconnected")
                        (signal 'nnus-ipc-disconnected (list emsg))
                      (signal 'nnus-ipc-rpc-error
                              (list code emsg edata))))
                (cons (plist-get msg :r) rblob)))))
      (process-put proc 'nnus-ipc-pending
                   (delq entry (process-get proc 'nnus-ipc-pending))))))

(defun nnus-ipc-request-async
    (proc method &optional params callback error-callback blob)
  "Send asynchronous RPC METHOD with PARAMS on PROC.
CALLBACK is called as `(RESULT BLOB)' on success; ERROR-CALLBACK is
called as `(ERR-PLIST)' on failure.  Optional BLOB is a unibyte
string.  Returns the numeric request ID."
  (unless (process-live-p proc)
    (signal 'nnus-ipc-disconnected
            (list (format "Connection to nnusd closed before `%s'"
                          method))))
  (let* ((id (1+ (or (process-get proc 'nnus-ipc-next-id) 0)))
         (entry (cons id (list :done nil
                               :async t
                               :callback callback
                               :error-callback error-callback)))
         (env (list :i id
                    :m method
                    :p (or params (make-hash-table :test 'equal))))
         (wire (nnus-ipc--encode-frame ?q env blob)))
    (process-put proc 'nnus-ipc-next-id id)
    (process-put proc 'nnus-ipc-pending
                 (cons entry (process-get proc 'nnus-ipc-pending)))
    (condition-case err
        (process-send-string proc wire)
      (error
       (process-put proc 'nnus-ipc-pending
                    (delq entry (process-get proc 'nnus-ipc-pending)))
       (signal 'nnus-ipc-disconnected
               (list (error-message-string err)))))
    id))

(defun nnus-ipc--start-daemon (sock)
  "Spawn `nnusd' listening on SOCK and wait briefly for readiness."
  (let* ((prog (or (bound-and-true-p nnus-daemon-program) "nnusd"))
         (exe (executable-find prog)))
    (unless exe
      (error "Cannot find nnusd executable `%s'" prog))
    (setq nnus-ipc--daemon-process
          (start-process "nnusd" nil exe
                         "--foreground" "--socket" sock))
    (set-process-query-on-exit-flag nnus-ipc--daemon-process nil)
    (let ((deadline (+ (float-time) 3.0))
          (ready nil))
      (while (and (not ready)
                  (process-live-p nnus-ipc--daemon-process)
                  (< (float-time) deadline))
        (if (file-exists-p sock)
            (condition-case nil
                (let ((probe (make-network-process
                              :name "nnus-ipc-probe"
                              :family 'local
                              :service sock
                              :noquery t)))
                  (delete-process probe)
                  (setq ready t))
              (file-error (sleep-for 0.02)))
          (sleep-for 0.02))))))

(defun nnus-ipc-connected-p ()
  "Return non-nil when the shared `nnusd' connection is live."
  (and nnus-ipc--connection
       (process-live-p nnus-ipc--connection)))

(defun nnus-ipc-close-connection ()
  "Close the shared persistent `nnusd' connection if open."
  (let ((proc nnus-ipc--connection))
    (clrhash nnus-ipc--job-states)
    (setq nnus-ipc--connection nil
          nnus-ipc--connection-socket nil
          nnus-ipc--job-order nil
          nnus-ipc--job-waiters nil)
    (when proc
      (nnus-ipc-disconnect proc))))

(defun nnus-ipc-ensure-connection (&optional socket-file timeout)
  "Return the shared live `nnusd' connection, connecting if needed.
When SOCKET-FILE differs from the current connection's socket,
reconnect to the requested socket.  TIMEOUT is passed to
`nnus-ipc-connect'."
  (let ((sock (nnus-ipc-resolve-socket-file socket-file)))
    (when (and (nnus-ipc-connected-p)
               (not (equal sock nnus-ipc--connection-socket)))
      (nnus-ipc-close-connection))
    (unless (nnus-ipc-connected-p)
      (setq nnus-ipc--connection nil
            nnus-ipc--connection-socket nil)
      (let ((proc
             (condition-case err
                 (nnus-ipc-connect sock timeout)
               (file-error
                (if nnus-ipc-auto-start
                    (progn
                      (nnus-ipc--start-daemon sock)
                      (nnus-ipc-connect sock timeout))
                  (signal (car err) (cdr err)))))))
        (setq nnus-ipc--connection proc
              nnus-ipc--connection-socket sock)))
    nnus-ipc--connection))

(defun nnus-ipc-reconnect (&optional socket-file timeout)
  "Force-reconnect the shared persistent `nnusd' connection.
SOCKET-FILE and TIMEOUT are passed to `nnus-ipc-ensure-connection'."
  (nnus-ipc-close-connection)
  (nnus-ipc-ensure-connection socket-file timeout))

(defun nnus-ipc-call (method &optional params blob timeout)
  "Invoke RPC METHOD with PARAMS on the shared `nnusd' connection.
Automatically reconnects once and retries if the daemon closed an
idle connection before replying.  Returns `(RESULT . REPLY-BLOB)'
like `nnus-ipc-request' with optional BLOB and TIMEOUT."
  (let ((proc (nnus-ipc-ensure-connection nil timeout)))
    (condition-case nil
        (nnus-ipc-request proc method params blob timeout)
      (nnus-ipc-disconnected
       (let ((fresh (nnus-ipc-reconnect nil timeout)))
         (nnus-ipc-request fresh method params blob timeout))))))

(defun nnus-ipc-call-async
    (method &optional params callback error-callback blob)
  "Invoke asynchronous RPC METHOD on the shared `nnusd' connection.
PARAMS, CALLBACK, ERROR-CALLBACK, and BLOB are passed to
`nnus-ipc-request-async'.  Reconnects once if the cached connection
was closed."
  (let ((proc (nnus-ipc-ensure-connection)))
    (condition-case nil
        (nnus-ipc-request-async
         proc method params callback error-callback blob)
      (nnus-ipc-disconnected
       (let ((fresh (nnus-ipc-reconnect)))
         (nnus-ipc-request-async
          fresh method params callback error-callback blob))))))

(defun nnus-ipc-connect (&optional socket-file timeout)
  "Connect to `nnusd' at SOCKET-FILE and complete the `hello' handshake.
TIMEOUT specifies the handshake timeout in seconds (default
`nnus-ipc-timeout').  Returns the live network process with
`:hello' stored on its plist."
  (let* ((sock (nnus-ipc-resolve-socket-file socket-file))
         (buf (nnus-ipc--make-process-buffer))
         (proc nil))
    (condition-case err
        (progn
          (setq proc
                (make-network-process
                 :name "nnus-ipc"
                 :buffer buf
                 :family 'local
                 :service sock
                 :coding 'binary
                 :noquery t
                 :filter #'nnus-ipc--filter
                 :sentinel #'nnus-ipc--sentinel))
          (setq nnus-ipc--session-counter
                (1+ nnus-ipc--session-counter))
          (let* ((session (format "nnus-el-%d-%d"
                                  (emacs-pid)
                                  nnus-ipc--session-counter))
                 (ver (or (bound-and-true-p nnus-version)
                          "0.3.0"))
                 (params (list :proto nnus-ipc-protocol-version
                               :client (format "nnus.el/%s" ver)
                               :emacs emacs-version
                               :session session))
                 (reply (nnus-ipc-request
                         proc "hello" params nil timeout))
                 (hello (car reply)))
            (process-put proc 'nnus-ipc-hello hello)
            proc))
      (error
       (when (and proc (process-live-p proc))
         (delete-process proc))
       (when (buffer-live-p buf)
         (kill-buffer buf))
       (signal (car err) (cdr err))))))

(defun nnus-ipc-disconnect (proc)
  "Close `nnusd' connection PROC and clean up its receive buffer."
  (when proc
    (let ((buf (process-buffer proc)))
      (when (process-live-p proc)
        (delete-process proc))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(defun nnus-ipc--make-pattern (len)
  "Return a deterministic unibyte string of LEN bytes."
  (let ((s (make-string len 0)))
    (dotimes (i len)
      (aset s i (logand i #xff)))
    s))

(defun nnus-ipc-ping (&optional socket-file bytes mode timeout)
  "Connect to `nnusd' at SOCKET-FILE, run `hello' and `ping'.
BYTES is the payload size to echo (default 0).  MODE is one of
\"auto\", \"stage\", or \"inband\".  TIMEOUT is the RPC timeout in
seconds.  Returns a diagnostic plist describing the round-trip."
  (let* ((n (or bytes 0))
         (req-mode (or mode "auto"))
         (t0 (float-time))
         (proc (nnus-ipc-connect socket-file timeout)))
    (unwind-protect
        (let* ((hello (process-get proc 'nnus-ipc-hello))
               (stage-dir (plist-get hello :stage))
               (payload (nnus-ipc--make-pattern n))
               (use-stage
                (cond
                 ((equal req-mode "stage")
                  (unless stage-dir
                    (error "Daemon disabled staging bypass"))
                  t)
                 ((equal req-mode "inband") nil)
                 (t (and stage-dir (> n nnus-ipc-stage-threshold)))))
               (req-file
                (when use-stage
                  (let ((f (expand-file-name "el-ping-req" stage-dir))
                        (coding-system-for-write 'binary))
                    (with-temp-file f
                      (set-buffer-multibyte nil)
                      (insert payload))
                    f)))
               (params (if req-file
                           (list :bytes n :mode req-mode
                                 :file req-file)
                         (list :bytes n :mode req-mode)))
               (reply (nnus-ipc-request
                       proc "ping" params
                       (unless req-file payload)
                       timeout))
               (res (car reply))
               (rblob (cdr reply))
               (rfile (plist-get res :file))
               (echoed
                (if rfile
                    (prog1
                        (with-temp-buffer
                          (set-buffer-multibyte nil)
                          (insert-file-contents-literally rfile)
                          (buffer-substring-no-properties
                           (point-min) (point-max)))
                      (ignore-errors (delete-file rfile)))
                  rblob)))
          (unless (equal echoed payload)
            (error "Echo mismatch: sent %d bytes, got %d bytes"
                   (length payload) (length echoed)))
          (list :ok t
                :server (plist-get hello :server)
                :proto (plist-get hello :proto)
                :stage stage-dir
                :stage-enabled (and stage-dir t)
                :bytes (plist-get res :bytes)
                :mode (plist-get res :mode)
                :pid (plist-get res :pid)
                :rtt-ms (* 1e3 (- (float-time) t0))))
      (nnus-ipc-disconnect proc))))

(provide 'nnus-ipc)
;;; nnus-ipc.el ends here
