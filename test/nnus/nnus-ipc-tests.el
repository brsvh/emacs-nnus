;;; nnus-ipc-tests.el --- IPC framing and client tests -*- lexical-binding: t; -*-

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

;; ERT tests for `nnus-ipc.el': hardened filter semantics (error
;; safety, re-entrancy, non-UTF-8 blob fidelity, random chunking,
;; malformed headers, 4 MiB / 64 MiB hard wire limits) and live
;; `nnusd' handshake/echo integration when `NNUSD_BIN' is provided.

;;; Code:

(require 'cl-lib)
(require 'ert)
(require 'nnus)
(require 'nnus-ipc)
(require 'nnus-test-helpers)

(defun nnus-ipc-test--frame (kind json &optional blob)
  "Build a raw unibyte frame with KIND, UTF-8 JSON, and raw BLOB."
  (let ((j (encode-coding-string json 'utf-8))
        (b (or blob (unibyte-string))))
    (concat (encode-coding-string
             (format "%08x%08x%c\n" (length j) (length b) kind)
             'us-ascii)
            j b)))

(defun nnus-ipc-test--feed (proc data chunk-size)
  "Feed unibyte DATA into `nnus-ipc--filter' for PROC in CHUNK-SIZE."
  (let ((i 0)
        (n (length data)))
    (while (< i n)
      (nnus-ipc--filter
       proc (substring data i (min n (+ i chunk-size))))
      (setq i (+ i chunk-size)))))

(defun nnus-ipc-test--with-pipe (fn)
  "Run FN with a fresh dummy pipe process backed by a rx buffer."
  (let* ((buf (nnus-ipc--make-process-buffer " *nnus-ipc-test*"))
         (proc (make-pipe-process :name "nnus-ipc-test"
                                  :noquery t
                                  :buffer buf
                                  :sentinel #'ignore)))
    (set-process-filter proc #'ignore)
    (unwind-protect
        (funcall fn proc buf)
      (when (process-live-p proc)
        (delete-process proc))
      (when (buffer-live-p buf)
        (kill-buffer buf)))))

(ert-deftest nnus-ipc-dispatch-error-does-not-wedge-p ()
  "Verify a failing callback neither wedges nor replays frames."
  (nnus-ipc-test--with-pipe
   (lambda (proc buf)
     (let* ((seen nil)
            (nnus-ipc--dispatch-function
             (lambda (_p _k msg _b _bb _e)
               (push (plist-get msg :i) seen)
               (when (eql (plist-get msg :i) 3)
                 (error "Boom"))))
            (data
             (mapconcat
              (lambda (i)
                (nnus-ipc-test--frame
                 ?r (format "{\"i\":%d,\"r\":{}}" i)))
              (number-sequence 1 6)
              "")))
       (nnus-ipc-test--feed proc data 7)
       (should (equal (nreverse seen) '(1 2 3 4 5 6)))
       (should (= (with-current-buffer buf (buffer-size)) 0))
       (setq seen nil)
       (nnus-ipc--filter proc "")
       (should (null seen))))))

(ert-deftest nnus-ipc-reentrant-filter-preserves-order-p ()
  "Verify re-entrant filter delivery neither duplicates nor corrupts."
  (nnus-ipc-test--with-pipe
   (lambda (proc buf)
     (let* ((seen nil)
            (rest (concat
                   (nnus-ipc-test--frame ?e "{\"m\":\"b\",\"i\":2}")
                   (nnus-ipc-test--frame ?e "{\"m\":\"c\",\"i\":3}")))
            (nnus-ipc--dispatch-function
             (lambda (p _k msg _b _bb _e)
               (push (plist-get msg :i) seen)
               (when (eql (plist-get msg :i) 1)
                 (nnus-ipc--filter p rest)))))
       (nnus-ipc--filter
        proc (nnus-ipc-test--frame ?e "{\"m\":\"a\",\"i\":1}"))
       (should (equal (nreverse seen) '(1 2 3)))
       (with-current-buffer buf
         (should (= (buffer-size) 0))
         (should-not nnus-ipc--in-filter))))))

(ert-deftest nnus-ipc-binary-blob-and-utf8-fidelity-p ()
  "Verify non-UTF-8 raw blobs stay byte-exact unibyte and UTF-8 decodes."
  (nnus-ipc-test--with-pipe
   (lambda (proc _buf)
     (let* ((raw (unibyte-string
                  #x53 #x75 #x62 #x6a #x3a #x20 #xe9 #xe8
                  #xff #x00 #x0d #x0a #x80 #xc3 #x28))
            (utf (encode-coding-string "日本語 ünïcødé\n" 'utf-8))
            (got-raw nil)
            (got-utf nil)
            (target (generate-new-buffer " *nnus-ipc-target*"))
            (nnus-ipc--dispatch-function
             (lambda (_p _k msg b bb e)
               (pcase (plist-get msg :i)
                 (1 (setq got-raw
                          (with-current-buffer b
                            (buffer-substring-no-properties bb e))))
                 (2 (with-current-buffer target
                      (erase-buffer))
                    (with-current-buffer b
                      (decode-coding-region bb e 'utf-8-unix target))
                    (setq got-utf
                          (with-current-buffer target
                            (buffer-string))))))))
       (unwind-protect
           (progn
             (nnus-ipc-test--feed
              proc
              (concat
               (nnus-ipc-test--frame
                ?r "{\"i\":1,\"r\":{\"raw\":true}}" raw)
               (nnus-ipc-test--frame ?r "{\"i\":2,\"r\":{}}" utf))
              5)
             (should (equal got-raw raw))
             (should-not (multibyte-string-p got-raw))
             (should (equal got-utf "日本語 ünïcødé\n")))
         (when (buffer-live-p target)
           (kill-buffer target)))))))

(ert-deftest nnus-ipc-random-chunking-2000-frames-p ()
  "Verify 2,000 frames with binary blobs survive random chunk sizes."
  (nnus-ipc-test--with-pipe
   (lambda (proc _buf)
     (random "nnus-ipc")
     (let ((frames nil)
           (expect nil)
           (seen nil))
       (dotimes (i 2000)
         (let ((blob (apply #'unibyte-string
                            (cl-loop repeat (random 300)
                                     collect (random 256)))))
           (push (nnus-ipc-test--frame
                  ?e
                  (format
                   "{\"i\":%d,\"m\":\"x\",\"p\":{\"s\":\"\\u4e2d %d\"}}"
                   i i)
                  blob)
                 frames)
           (push (cons i blob) expect)))
       (let ((nnus-ipc--dispatch-function
              (lambda (_p _k msg b bb e)
                (push (cons (plist-get msg :i)
                            (with-current-buffer b
                              (buffer-substring-no-properties bb e)))
                      seen)))
             (data (apply #'concat (nreverse frames)))
             (pos 0))
         (while (< pos (length data))
           (let ((n (1+ (random 9000))))
             (nnus-ipc--filter
              proc (substring data pos (min (length data) (+ pos n))))
             (setq pos (+ pos n))))
         (should (equal (nreverse seen) (nreverse expect))))))))

(ert-deftest nnus-ipc-malformed-and-oversized-headers-p ()
  "Verify malformed headers and >4 MiB / >64 MiB ceilings abort early."
  (dolist (hdr '("zzzzzzzzzzzzzzzzzz{\"i\":1}"
                 "0040000100000000r\n"
                 "0000000204000001r\n"))
    (nnus-ipc-test--with-pipe
     (lambda (proc buf)
       (let* ((perr nil)
              (dispatched 0)
              (nnus-ipc--protocol-error-function
               (lambda (_p pos) (setq perr pos)))
              (nnus-ipc--dispatch-function
               (lambda (&rest _) (setq dispatched (1+ dispatched)))))
         (nnus-ipc--filter proc hdr)
         (should (eql perr 1))
         (should (= dispatched 0))
         (should (= (with-current-buffer buf (buffer-size)) 0)))))))

(ert-deftest nnus-ipc-40kib-degraded-inband-blob-p ()
  "Verify a 40 KiB in-band blob passes under the 64 MiB hard limit."
  (nnus-ipc-test--with-pipe
   (lambda (proc _buf)
     (let* ((blob (nnus-ipc--make-pattern (* 40 1024)))
            (got nil)
            (nnus-ipc--dispatch-function
             (lambda (_p _k _m b bb e)
               (setq got
                     (with-current-buffer b
                       (buffer-substring-no-properties bb e))))))
       (nnus-ipc-test--feed
        proc (nnus-ipc-test--frame ?r "{\"i\":1,\"r\":{}}" blob) 4096)
       (should (equal got blob))
       (should-not (multibyte-string-p got))))))

(ert-deftest nnus-ipc-outbound-multibyte-frame-byte-length-p ()
  "Verify outbound multibyte JSON uses UTF-8 byte length in JLEN."
  (nnus-ipc-test--with-pipe
   (lambda (proc _buf)
     (let* ((blob (unibyte-string #xff #x00 #x80))
            (wire (nnus-ipc--encode-frame
                   ?q
                   (list :i 7 :m "ping" :p (list :text "你好世界 café"))
                   blob))
            (jlen (string-to-number (substring wire 0 8) 16))
            (blen (string-to-number (substring wire 8 16) 16))
            (got-msg nil)
            (got-blob nil)
            (nnus-ipc--dispatch-function
             (lambda (_p _k msg b bb e)
               (setq got-msg msg
                     got-blob
                     (with-current-buffer b
                       (buffer-substring-no-properties bb e))))))
       (should-not (multibyte-string-p wire))
       (should (= (+ 18 jlen blen) (length wire)))
       (should (= blen 3))
       (nnus-ipc-test--feed proc wire 7)
       (should (equal (plist-get (plist-get got-msg :p) :text)
                      "你好世界 café"))
       (should (equal got-blob blob))))))

(ert-deftest nnus-ipc-corrupt-json-triggers-protocol-error-p ()
  "Verify invalid JSON invokes protocol error and clears pending."
  (nnus-ipc-test--with-pipe
   (lambda (proc buf)
     (let* ((perr nil)
            (entry (cons 1 (list :done nil)))
            (nnus-ipc--protocol-error-function
             (lambda (p pos)
               (setq perr pos)
               (nnus-ipc--default-protocol-error p pos))))
       (process-put proc 'nnus-ipc-pending (list entry))
       (nnus-ipc--filter proc "0000000300000000r\n{{{")
       (should (eql perr 1))
       (should (plist-get (cdr entry) :done))
       (should (null (process-get proc 'nnus-ipc-pending)))
       (should (= (with-current-buffer buf (buffer-size)) 0))))))

(ert-deftest nnus-ipc-non-object-json-triggers-protocol-error-p ()
  "Verify non-object or trailing JSON triggers protocol error."
  (dolist (bad '("null" "123" "[1,2]" "\"str\"" "true" "{\"i\":1}x"))
    (nnus-ipc-test--with-pipe
     (lambda (proc buf)
       (let* ((perr nil)
              (dispatched 0)
              (entry (cons 1 (list :done nil)))
              (nnus-ipc--protocol-error-function
               (lambda (p pos)
                 (setq perr pos)
                 (nnus-ipc--default-protocol-error p pos)))
              (nnus-ipc--dispatch-function
               (lambda (&rest _) (setq dispatched (1+ dispatched)))))
         (process-put proc 'nnus-ipc-pending (list entry))
         (nnus-ipc--filter proc (nnus-ipc-test--frame ?r bad))
         (should (eql perr 1))
         (should (= dispatched 0))
         (should (plist-get (cdr entry) :done))
         (should (null (process-get proc 'nnus-ipc-pending)))
         (should (= (with-current-buffer buf (buffer-size)) 0)))))))

(ert-deftest nnus-ipc-disconnect-in-dispatch-does-not-error-p ()
  "Verify disconnecting inside a callback stops draining cleanly."
  (nnus-ipc-test--with-pipe
   (lambda (proc buf)
     (let* ((seen nil)
            (nnus-ipc--dispatch-function
             (lambda (p _k msg _b _bb _e)
               (push (plist-get msg :i) seen)
               (nnus-ipc-disconnect p)))
            (data (concat
                   (nnus-ipc-test--frame ?e "{\"i\":1,\"m\":\"a\"}")
                   (nnus-ipc-test--frame ?e "{\"i\":2,\"m\":\"b\"}"))))
       (nnus-ipc--filter proc data)
       (should (equal seen '(1)))
       (should-not (buffer-live-p buf))))))

(ert-deftest nnus-ipc-sentinel-clears-pending-on-disconnect-p ()
  "Verify sentinel wakes and clears pending requests on disconnect."
  (nnus-ipc-test--with-pipe
   (lambda (proc _buf)
     (let ((entry (cons 42 (list :done nil))))
       (process-put proc 'nnus-ipc-pending (list entry))
       (delete-process proc)
       (nnus-ipc--sentinel proc "deleted\n")
       (should (plist-get (cdr entry) :done))
       (should (equal (plist-get (plist-get (plist-get (cdr entry) :msg)
                                            :e)
                                 :code)
                      "disconnected"))
       (should (null (process-get proc 'nnus-ipc-pending)))))))

(ert-deftest nnus-ipc-request-rejects-reentrant-in-filter-p ()
  "Verify synchronous `nnus-ipc-request' errors inside the IPC filter."
  (nnus-ipc-test--with-pipe
   (lambda (proc buf)
     (with-current-buffer buf
       (setq nnus-ipc--in-filter t))
     (should-error (nnus-ipc-request proc "ping" '(:bytes 0))))))

(ert-deftest nnus-ipc-async-callback-runs-off-filter-p ()
  "Verify async RPC callbacks execute off the process filter stack."
  (nnus-ipc-test--with-pipe
   (lambda (proc buf)
     (let ((ran nil)
           (in-filter-when-run :unset)
           (got-res nil)
           (got-blob nil)
           (entry nil))
       (setq entry
             (cons 7
                   (list :done nil
                         :async t
                         :callback
                         (lambda (res blob)
                           (setq ran t
                                 in-filter-when-run
                                 (buffer-local-value
                                  'nnus-ipc--in-filter buf)
                                 got-res res
                                 got-blob blob)))))
       (process-put proc 'nnus-ipc-pending (list entry))
       (nnus-ipc--filter
        proc (nnus-ipc-test--frame ?r "{\"i\":7,\"r\":{\"ok\":true}}"))
       ;; Must NOT have run synchronously inside the filter.
       (should-not ran)
       (sleep-for 0.02)
       (should ran)
       (should-not in-filter-when-run)
       (should (eq (plist-get got-res :ok) t))
       (should (equal got-blob (unibyte-string)))))))

(ert-deftest nnus-ipc-wait-policy-and-job-tracker-p ()
  "Verify `nnus-ipc-remote-wait-policy' and job tracker callbacks."
  (let ((nnus-ipc-remote-wait-policy 'non-blocking))
    (should-not (nnus-ipc-should-wait-p t t))
    (should-not (nnus-ipc-should-wait-p nil t)))
  (let ((nnus-ipc-remote-wait-policy 'wait-empty))
    (should (nnus-ipc-should-wait-p nil t))
    (should-not (nnus-ipc-should-wait-p t nil)))
  (let ((nnus-ipc-remote-wait-policy 'wait-explicit))
    (should (nnus-ipc-should-wait-p t nil))
    (should-not (nnus-ipc-should-wait-p nil t)))
  ;; Job completion fires off-filter callback and satisfies waiter.
  (let ((nnus-ipc--job-states (make-hash-table :test 'eql))
        (nnus-ipc--job-order nil)
        (nnus-ipc--job-waiters nil)
        (cb-res nil))
    (nnus-ipc-on-jobs-done
     [901 902] (lambda (ht) (setq cb-res ht)))
    (nnus-ipc--record-job-event '(:job 901 :state "done" :count 4))
    (sleep-for 0.02)
    (should-not cb-res)
    (nnus-ipc--record-job-event '(:job 902 :state "done" :count 2))
    (should-not cb-res)
    (sleep-for 0.02)
    (should (hash-table-p cb-res))
    (should (= (plist-get (gethash 901 cb-res) :count) 4))
    (let ((w (nnus-ipc-wait-jobs [901 902] 1.0 "test")))
      (should (eq (plist-get w :status) 'done))))
  ;; Pressing C-g (`quit') detaches cleanly without error.
  (nnus-ipc-test--with-pipe
   (lambda (proc _buf)
     (let ((nnus-ipc--connection proc)
           (nnus-ipc--job-states (make-hash-table :test 'eql)))
       (cl-letf (((symbol-function 'accept-process-output)
                  (lambda (&rest _) (signal 'quit nil))))
         (let ((w (nnus-ipc-wait-jobs '(999) 5.0 "Refresh")))
           (should (eq (plist-get w :status) 'detached))
           (should (process-live-p proc))))))))

(ert-deftest nnus-ipc-live-daemon-ping-p ()
  "Verify live `nnusd' handshake and 40 KiB echo when NNUSD_BIN is set."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-ipc-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (process-environment (nnus-test-sandbox-env dir))
           (daemon nil))
      (unwind-protect
          (progn
            (setq daemon (nnus-test-start-daemon
                          "nnusd-test" nnusd sock))
            (should (file-exists-p sock))
            (let ((res (nnus-ipc-ping sock (* 40 1024) "auto")))
              (should (plist-get res :ok))
              (should (eql (plist-get res :proto) 1))
              (should (eql (plist-get res :bytes) (* 40 1024)))
              (should (equal (plist-get res :mode) "inband"))
              (should-not (plist-get res :stage-enabled))))
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(ert-deftest nnus-ipc-live-daemon-sigkill-recovery-and-reconnect-p ()
  "Verify Emacs detects `SIGKILL' crash and reconnects cleanly."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-kill-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (db (expand-file-name "meta.sqlite" dir))
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (process-environment (nnus-test-sandbox-env dir))
           (daemon1 nil)
           (daemon2 nil))
      (unwind-protect
          (progn
            (setq daemon1 (nnus-test-start-daemon
                           "nnusd-kill-1" nnusd sock db))
            (let ((r1 (car (nnus-ipc-call
                            "ping" '(:bytes 128 :mode "inband")))))
              (should (eq (plist-get r1 :ok) t))
              (should (nnus-ipc-connected-p)))
            ;; Hard-kill daemon (`SIGKILL`) and wait for sentinel.
            (signal-process daemon1 'SIGKILL)
            (let ((deadline (+ (float-time) 3.0)))
              (while (and (nnus-ipc-connected-p)
                          (< (float-time) deadline))
                (accept-process-output nil 0.02)))
            (should-not (nnus-ipc-connected-p))
            ;; Start replacement daemon on same socket; client
            ;; reconnects seamlessly on the next RPC call.
            (setq daemon2 (nnus-test-start-daemon
                           "nnusd-kill-2" nnusd sock db))
            (let ((r2 (car (nnus-ipc-call
                            "ping" '(:bytes 256 :mode "inband")))))
              (should (eq (plist-get r2 :ok) t))
              (should (= (plist-get r2 :bytes) 256))
              (should (nnus-ipc-connected-p))))
        (nnus-ipc-close-connection)
        (nnus-test-stop-daemon daemon1)
        (nnus-test-stop-daemon daemon2)
        (ignore-errors (delete-directory dir t))))))

(ert-deftest nnus-ipc-live-remote-wait-policy-runtime-p ()
  "Verify `nnus-ipc-remote-wait-policy' modes against live `nnusd'."
  (when-let* ((nnusd (nnus-test-find-nnusd)))
    (let* ((dir (make-temp-file "nnus-el-pol-" t))
           (sock (expand-file-name "nnusd.sock" dir))
           (db (expand-file-name "meta.sqlite" dir))
           (nnus-ipc-socket-file sock)
           (nnus-ipc-auto-start nil)
           (process-environment (nnus-test-sandbox-env dir))
           (daemon nil))
      (unwind-protect
          (progn
            (setq daemon (nnus-test-start-daemon
                          "nnusd-pol" nnusd sock db))
            (dolist (spec '((non-blocking t nil nil)
                            (wait-empty nil t t)
                            (wait-empty t nil nil)
                            (wait-explicit t nil t)
                            (wait-explicit nil t nil)))
              (let* ((policy (nth 0 spec))
                     (explicit-p (nth 1 spec))
                     (empty-p (nth 2 spec))
                     (expect-wait (nth 3 spec))
                     (nnus-ipc-remote-wait-policy policy)
                     (res (car (nnus-ipc-call
                                "sync.now" '(:groups "all"))))
                     (job (plist-get res :job))
                     (should-wait (nnus-ipc-should-wait-p
                                   explicit-p empty-p)))
                (should (integerp job))
                (should (eq (not (null should-wait)) expect-wait))
                (when should-wait
                  (let ((w (nnus-ipc-wait-jobs
                            (list job) 3.0 "Sync")))
                    (should (eq (plist-get w :status) 'done)))))))
        (nnus-ipc-close-connection)
        (nnus-test-stop-daemon daemon)
        (ignore-errors (delete-directory dir t))))))

(provide 'nnus-ipc-tests)
;;; nnus-ipc-tests.el ends here
