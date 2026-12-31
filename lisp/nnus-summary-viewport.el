;;; nnus-summary-viewport.el --- Summary widgets, cache, and slice engine -*- lexical-binding: t; -*-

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

;; TextUI custom block widgets, sticky two-zone `header-line-format',
;; single-row optimistic in-place repainting, 3-window prefetch
;; caching, anchor-centric multi-line viewport packing, virtual line
;; motion, and mark/process RPC helpers for `*nnus-summary*'.
;;
;; Depends one-way on `nnus-summary-core'.

;;; Code:

(require 'cl-lib)
(require 'nnus-faces)
(require 'nnus-ipc)
(require 'nnus-render)
(require 'nnus-summary-core)
(require 'nnus-summary-format)
(require 'nnus-util)
(require 'nnus-window)
(require 'seq)
(require 'subr-x)
(require 'textui)
(require 'wid-edit)

(defvar nnus-summary--cache-limit 3
  "Maximum number of prefetched window slices cached per buffer.")

;;;; TextUI Custom Block Widgets (`define-widget')

(defun nnus-summary-viewport--rows-layout (widget width)
  "Build plain text and render metadata for WIDGET within WIDTH cols."
  (let* ((st (nnus-summary-st))
         (w (max 36 (or width 80)))
         (ctx (nnus-summary-build-format-ctx w))
         (rendered (nnus-summary-format-viewport ctx)))
    (ignore widget)
    (setf (nnus-summary-s-pending-render st) rendered
          (nnus-summary-s-row-spans st) (plist-get rendered :row-spans)
          (nnus-summary-s-leading-w st) (plist-get rendered :leading-w)
          (nnus-summary-s-banner-lines st)
          (or (plist-get rendered :banner-lines) 0)
          (nnus-summary-s-rendered-snap st) nnus-summary-snap
          (nnus-summary-s-rendered-active-aid st)
          nnus-summary-current-article
          (nnus-summary-s-rendered-layout st) nnus-summary-layout-mode)
    (plist-get rendered :text)))

(defun nnus-summary-viewport--paint-rows (widget from to)
  "Install propertized Summary rows into FROM..TO for WIDGET."
  (let* ((inhibit-read-only t)
         (inhibit-modification-hooks t)
         (buffer-undo-list t)
         (st (nnus-summary-st))
         (rendered (nnus-summary-s-pending-render st)))
    (when rendered
      (let ((ptext (plist-get rendered :text)))
        (save-excursion
          (delete-region from to)
          (goto-char from)
          (insert ptext)
          (when widget
            (set-marker (widget-get widget :from) from)
            (set-marker (widget-get widget :to) (point)))))
      (setf (nnus-summary-s-pending-render st) nil))))

(defun nnus-summary-viewport--rows-attach (widget from to)
  "Attach `nnus-summary-rows' WIDGET to FROM..TO and paint properties."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-rows-widget (nnus-summary-st)) widget)
  (nnus-summary-viewport--paint-rows widget from to)
  (nnus-summary-sync-current-overlay))

(define-widget 'nnus-summary-rows 'default
  "Top-level block widget rendering `*nnus-summary*' rows."
  :textui-layout #'nnus-summary-viewport--rows-layout
  :textui-attach #'nnus-summary-viewport--rows-attach)

;;;; Sticky Two-Zone `header-line-format' and Classic Block Fallback

(defun nnus-summary-render-header-line ()
  "Return propertized two-zone sticky `header-line-format' string."
  (let* ((st (nnus-summary-st))
         (spec
          (nnus-summary-format-header-spec
           (list :server-kind (nnus-summary-s-server-kind st)
                 :group-kind (nnus-summary-s-group-kind st)
                 :group-name nnus-summary-group-name
                 :search-query nnus-summary-search-query
                 :closed (nnus-summary-s-closed st)
                 :plugged nnus-plugged
                 :syncing (or nnus-summary-sync-job
                              nnus-summary-refer-pending)
                 :last-sync (nnus-summary-s-last-sync st)
                 :writeback-failed (nnus-summary-s-writeback-failed st)
                 :writeback-pending
                 (nnus-summary-s-writeback-pending st)
                 :search-partial (nnus-summary-s-search-partial st)
                 :search-unindexed (nnus-summary-s-search-unindexed st)
                 :limit-depth nnus-summary-limit-depth
                 :limit-label (nnus-summary-s-limit-label st)
                 :pending-new nnus-summary-pending-new
                 :process-count nnus-summary-process-count
                 :symbolic-arg nnus-summary-symbolic-arg
                 :read-only (nnus-summary-s-read-only st)
                 :ephemeral (nnus-summary-s-ephemeral st)
                 :layout-mode nnus-summary-layout-mode
                 :sort-label nnus-summary-sort-label
                 :unread nnus-summary-unread
                 :total nnus-summary-total))))
    (nnus-render-header-line-zones spec (window-body-width))))

(defun nnus-summary-sync-header-line ()
  "Sync buffer-local `header-line-format' with `nnus-ui-use-header-line'."
  (setq-local header-line-format
              (when nnus-ui-use-header-line
                '(:eval (nnus-summary-render-header-line)))))

(defun nnus-summary-viewport--header-layout (widget width)
  "Lay out classic Summary header line for WIDGET at WIDTH."
  (let* ((title (widget-get widget :title))
         (eph (widget-get widget :ephemeral))
         (pend (widget-get widget :pending))
         (stat (widget-get widget :status))
         (text (concat title eph pend stat)))
    (concat (nnus-render-fit-width text (max 24 (1- width)) t)
            "\n")))

(defun nnus-summary-viewport--paint-header (widget from to)
  "Apply classic Summary header semantic faces for WIDGET on FROM..TO."
  (let* ((inhibit-read-only t)
         (buffer-undo-list t)
         (title-len (length (or (widget-get widget :title) "")))
         (eph-len (length (or (widget-get widget :ephemeral) "")))
         (pend-len (length (or (widget-get widget :pending) "")))
         (end (max from (1- to)))
         (p-title (min end (+ from title-len)))
         (p-eph (min end (+ p-title eph-len)))
         (p-pend (min end (+ p-eph pend-len))))
    (add-text-properties from to '(read-only t front-sticky t))
    (put-text-property from p-title 'face 'nnus-header)
    (when (< p-title p-eph)
      (put-text-property p-title p-eph 'face 'nnus-header-status))
    (when (< p-eph p-pend)
      (put-text-property p-eph p-pend 'face 'nnus-summary-pending))
    (when (< p-pend end)
      (put-text-property p-pend end 'face 'nnus-header-status))))

(defun nnus-summary-viewport--header-attach (widget from to)
  "Attach classic Summary header WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-header-widget (nnus-summary-st)) widget)
  (nnus-summary-viewport--paint-header widget from to))

(define-widget 'nnus-summary-header 'default
  "Zero-pixel-measure single-line classic header block widget."
  :textui-layout #'nnus-summary-viewport--header-layout
  :textui-attach #'nnus-summary-viewport--header-attach)

(defun nnus-summary-viewport--footer-layout (widget width)
  "Lay out classic Summary footer line for WIDGET at WIDTH."
  (concat (nnus-render-fit-width
           (or (widget-get widget :text) "")
           (max 24 (1- width)) t)
          "\n"))

(defun nnus-summary-viewport--footer-attach (widget from to)
  "Attach classic Summary footer WIDGET to FROM..TO."
  (nnus-window-block-attach widget from to)
  (setf (nnus-summary-s-footer-widget (nnus-summary-st)) widget)
  (let ((inhibit-read-only t)
        (buffer-undo-list t))
    (set-text-properties
     from to '(face nnus-header-status read-only t front-sticky t))))

(define-widget 'nnus-summary-footer 'default
  "Zero-pixel-measure single-line classic footer block widget."
  :textui-layout #'nnus-summary-viewport--footer-layout
  :textui-attach #'nnus-summary-viewport--footer-attach)

(defun nnus-summary-refresh-viewport-in-place ()
  "Update rows (and classic footer when active) in place at same width.
Returns non-nil if the fast path succeeded; nil requests full refresh."
  (let* ((st (nnus-summary-st))
         (rw (nnus-summary-s-rows-widget st))
         (fw (unless nnus-ui-use-header-line
               (nnus-summary-s-footer-widget st)))
         (win (get-buffer-window (current-buffer) t))
         (w (and (window-live-p win)
                 (max 0 (1- (window-body-width win)))))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (rend-old (and (markerp r-to)
                        (eq (marker-buffer r-to) (current-buffer))
                        (marker-position r-to))))
    (cond
     ((and nnus-ui-use-header-line
           w (boundp 'textui--last-width) (eql w textui--last-width)
           rbeg rend-old
           (<= (point-min) rbeg) (<= rbeg rend-old)
           (<= rend-old (point-max)))
      (let* ((inhibit-read-only t)
             (inhibit-modification-hooks t)
             (buffer-undo-list t)
             (rows-text (nnus-summary-viewport--rows-layout rw w)))
        (delete-region rbeg rend-old)
        (goto-char rbeg)
        (insert rows-text)
        (let ((rend (point)))
          (set-marker r-from rbeg)
          (set-marker r-to rend)
          (setf (nnus-summary-s-pending-render st) nil)))
      (nnus-summary-sync-current-overlay)
      (buffer-disable-undo)
      t)
     ((not nnus-ui-use-header-line)
      (let* ((f-from (and fw (widget-get fw :from)))
             (f-to (and fw (widget-get fw :to)))
             (fbeg-old (and (markerp f-from)
                            (eq (marker-buffer f-from) (current-buffer))
                            (marker-position f-from)))
             (fend-old (and (markerp f-to)
                            (eq (marker-buffer f-to) (current-buffer))
                            (marker-position f-to))))
        (when (and w
                   (boundp 'textui--last-width)
                   (eql w textui--last-width)
                   rbeg rend-old fbeg-old fend-old
                   (<= (point-min) rbeg)
                   (<= rbeg rend-old)
                   (<= rend-old fbeg-old)
                   (<= fbeg-old fend-old)
                   (<= fend-old (point-max)))
          (widget-put fw :text (nnus-summary-footer-string))
          (let* ((inhibit-read-only t)
                 (inhibit-modification-hooks t)
                 (buffer-undo-list t)
                 (rows-text (nnus-summary-viewport--rows-layout rw w))
                 (foot-text (nnus-summary-viewport--footer-layout fw w))
                 (sep (if (> fbeg-old rend-old)
                          (buffer-substring rend-old fbeg-old)
                        "")))
            (delete-region rbeg fend-old)
            (goto-char rbeg)
            (insert rows-text)
            (let ((rend (point)))
              (when (> (length sep) 0)
                (insert sep))
              (let ((fbeg (point)))
                (insert foot-text)
                (let ((fend (point)))
                  (set-marker r-from rbeg)
                  (set-marker r-to rend)
                  (set-marker f-from fbeg)
                  (set-marker f-to fend)
                  (setf (nnus-summary-s-pending-render st) nil)
                  (set-text-properties
                   fbeg fend
                   '(face nnus-header-status
                          read-only t front-sticky t))))))
          (nnus-summary-sync-current-overlay)
          (buffer-disable-undo)
          t))))))

(defun nnus-summary-refresh-buffer (&optional buffer)
  "Refresh BUFFER with `textui-refresh' while keeping undo disabled."
  (let ((buf (or buffer (current-buffer))))
    (when (buffer-live-p buf)
      (with-current-buffer buf
        (buffer-disable-undo)
        (textui-refresh buf)
        (buffer-disable-undo)
        (when nnus-ui-use-header-line
          (force-mode-line-update))))))

;;;; Single-Row Optimistic In-Place Repaint (<= 2 ms Hot Path)

(defun nnus-summary-repaint-row (rel-idx)
  "Repaint only logical row REL-IDX in place using cached `row-spans'.
Shifts subsequent relative span offsets and widget markers when the
replacement length changes.  Returns non-nil on success."
  (let* ((st (nnus-summary-st))
         (rw (nnus-summary-s-rows-widget st))
         (fw (unless nnus-ui-use-header-line
               (nnus-summary-s-footer-widget st)))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (spans (nnus-summary-s-row-spans st))
         (n (length nnus-summary-rows)))
    (when (and rbeg (vectorp spans) (= (length spans) n)
               (>= rel-idx 0) (< rel-idx n))
      (let* ((old-sp (aref spans rel-idx))
             (p0 (+ rbeg (aref old-sp 0)))
             (p1 (+ rbeg (aref old-sp 1)))
             (win (get-buffer-window (current-buffer) t))
             (w (if (window-live-p win)
                    (max 36 (1- (window-body-width win)))
                  80))
             (ctx (nnus-summary-build-format-ctx w))
             (res (nnus-summary-format-single-row
                   ctx rel-idx (nnus-summary-s-leading-w st)))
             (text (plist-get res :text))
             (new-sp (plist-get res :span))
             (delta (- (length text) (- p1 p0))))
        (when (and (<= (point-min) p0) (<= p0 p1) (<= p1 (point-max)))
          (let ((pt-in-row (and (>= (point) p0) (< (point) p1))))
            (save-excursion
              (let ((inhibit-read-only t)
                    (inhibit-modification-hooks t)
                    (buffer-undo-list t)
                    (old-end (and (markerp r-to) (marker-position r-to)))
                    (f-from (and fw (widget-get fw :from)))
                    (f-to (and fw (widget-get fw :to)))
                    (fbeg-old (and fw (markerp (widget-get fw :from))
                                   (marker-position
                                    (widget-get fw :from))))
                    (fend-old (and fw (markerp (widget-get fw :to))
                                   (marker-position
                                    (widget-get fw :to)))))
                (delete-region p0 p1)
                (goto-char p0)
                (insert text)
                (aset spans rel-idx
                      (nnus-summary-shift-span
                       new-sp (aref old-sp 0)))
                (when (/= delta 0)
                  (let ((j (1+ rel-idx)))
                    (while (< j n)
                      (aset spans j
                            (nnus-summary-shift-span
                             (aref spans j) delta))
                      (setq j (1+ j))))
                  (when old-end
                    (set-marker r-to (+ old-end delta)))
                  (when (and f-from fbeg-old)
                    (set-marker f-from (+ fbeg-old delta)))
                  (when (and f-to fend-old)
                    (set-marker f-to (+ fend-old delta))))))
            (when pt-in-row
              (let ((dest (min (point-max)
                               (+ rbeg (aref (aref spans rel-idx) 2)))))
                (goto-char dest)
                (when (window-live-p win)
                  (set-window-point win dest)))))
          (nnus-summary-sync-current-overlay)
          t)))))

(defun nnus-summary-repaint-header ()
  "Repaint the Summary header in place after unread or status changes."
  (if nnus-ui-use-header-line
      (progn
        (nnus-summary-sync-header-line)
        (force-mode-line-update)
        t)
    (let* ((st (nnus-summary-st))
           (hw (nnus-summary-s-header-widget st))
           (rw (nnus-summary-s-rows-widget st))
           (fw (nnus-summary-s-footer-widget st))
           (win (get-buffer-window (current-buffer) t))
           (w (and (window-live-p win)
                   (max 0 (1- (window-body-width win)))))
           (h-from (and hw (widget-get hw :from)))
           (h-to (and hw (widget-get hw :to)))
           (r-from (and rw (widget-get rw :from)))
           (r-to (and rw (widget-get rw :to)))
           (f-from (and fw (widget-get fw :from)))
           (f-to (and fw (widget-get fw :to)))
           (hbeg (and (markerp h-from)
                      (eq (marker-buffer h-from) (current-buffer))
                      (marker-position h-from)))
           (hend-old (and (markerp h-to)
                          (eq (marker-buffer h-to) (current-buffer))
                          (marker-position h-to)))
           (rbeg-old (and (markerp r-from)
                          (eq (marker-buffer r-from) (current-buffer))
                          (marker-position r-from)))
           (rend-old (and (markerp r-to)
                          (eq (marker-buffer r-to) (current-buffer))
                          (marker-position r-to)))
           (fbeg-old (and (markerp f-from)
                          (eq (marker-buffer f-from) (current-buffer))
                          (marker-position f-from)))
           (fend-old (and (markerp f-to)
                          (eq (marker-buffer f-to) (current-buffer))
                          (marker-position f-to))))
      (when (and w hbeg hend-old rbeg-old rend-old fbeg-old fend-old
                 (<= (point-min) hbeg)
                 (<= hbeg hend-old)
                 (<= hend-old rbeg-old)
                 (<= rbeg-old rend-old)
                 (<= rend-old fbeg-old)
                 (<= fbeg-old fend-old)
                 (<= fend-old (point-max)))
        (let* ((title (format "%s  [%s  %d/%d unread]"
                              nnus-summary-group-name
                              (nnus-summary-s-server-name st)
                              nnus-summary-unread
                              nnus-summary-total))
               (eph (nnus-summary-header-badges))
               (pend (if (> nnus-summary-pending-new 0)
                         (format "  +%d new (M-g)"
                                 nnus-summary-pending-new)
                       ""))
               (stat (if (and nnus-summary-status
                              (not (string-empty-p
                                    nnus-summary-status)))
                         (format "  %s" nnus-summary-status)
                       "")))
          (widget-put hw :title title)
          (widget-put hw :ephemeral eph)
          (widget-put hw :pending pend)
          (widget-put hw :status stat)
          (let* ((inhibit-read-only t)
                 (inhibit-modification-hooks t)
                 (buffer-undo-list t)
                 (old-pt (point))
                 (new-text (nnus-summary-viewport--header-layout hw w))
                 (old-text (buffer-substring-no-properties
                            hbeg hend-old)))
            (unless (equal new-text old-text)
              (delete-region hbeg hend-old)
              (goto-char hbeg)
              (insert new-text)
              (let* ((hend-new (point))
                     (delta (- hend-new hend-old)))
                (set-marker h-from hbeg)
                (set-marker h-to hend-new)
                (set-marker r-from (+ rbeg-old delta))
                (set-marker r-to (+ rend-old delta))
                (set-marker f-from (+ fbeg-old delta))
                (set-marker f-to (+ fend-old delta))
                (nnus-summary-viewport--paint-header hw hbeg hend-new)
                (goto-char
                 (if (>= old-pt hend-old)
                     (+ old-pt delta)
                   (min old-pt hend-new)))
                (set-window-point win (point))
                (nnus-summary-sync-current-overlay))))
          t)))))

(defun nnus-summary-repaint-footer ()
  "Repaint the Summary footer (or sticky header-line) in place."
  (if nnus-ui-use-header-line
      (progn
        (force-mode-line-update)
        t)
    (let* ((fw (nnus-summary-s-footer-widget (nnus-summary-st)))
           (win (get-buffer-window (current-buffer) t))
           (w (and (window-live-p win)
                   (max 0 (1- (window-body-width win)))))
           (f-from (and fw (widget-get fw :from)))
           (f-to (and fw (widget-get fw :to)))
           (fbeg (and (markerp f-from)
                      (eq (marker-buffer f-from) (current-buffer))
                      (marker-position f-from)))
           (fend (and (markerp f-to)
                      (eq (marker-buffer f-to) (current-buffer))
                      (marker-position f-to))))
      (when (and w fbeg fend (<= (point-min) fbeg)
                 (<= fbeg fend) (<= fend (point-max)))
        (widget-put fw :text (nnus-summary-footer-string))
        (let* ((inhibit-read-only t)
               (inhibit-modification-hooks t)
               (buffer-undo-list t)
               (new-text (nnus-summary-viewport--footer-layout fw w))
               (old-text (buffer-substring-no-properties fbeg fend)))
          (unless (equal new-text old-text)
            (save-excursion
              (delete-region fbeg fend)
              (goto-char fbeg)
              (insert new-text)
              (let ((fend-new (point)))
                (set-marker f-from fbeg)
                (set-marker f-to fend-new)
                (set-text-properties
                 fbeg fend-new
                 '(face nnus-header-status
                        read-only t front-sticky t))))))
        t))))

(defun nnus-summary-render (_state)
  "Render `*nnus-summary*' as a TextUI block-only frame list."
  (nnus-summary-sync-header-line)
  (let* ((st (nnus-summary-st))
         (rows-block
          (list :type 'nnus-summary-rows
                :rows nnus-summary-rows
                :guides (nnus-summary-s-guides st)
                :start-index nnus-summary-start-index
                :syncing (and nnus-summary-sync-job t))))
    (if nnus-ui-use-header-line
        (progn
          (setf (nnus-summary-s-header-widget st) nil
                (nnus-summary-s-footer-widget st) nil)
          (list rows-block))
      (let* ((title (format "%s  [%s  %d/%d unread]"
                            nnus-summary-group-name
                            (nnus-summary-s-server-name st)
                            nnus-summary-unread
                            nnus-summary-total))
             (eph (nnus-summary-header-badges))
             (pend (if (> nnus-summary-pending-new 0)
                       (format "  +%d new (M-g)"
                               nnus-summary-pending-new)
                     ""))
             (stat (if (and nnus-summary-status
                            (not (string-empty-p
                                  nnus-summary-status)))
                       (format "  %s" nnus-summary-status)
                     ""))
             (footer (nnus-summary-footer-string)))
        (list
         (list :type 'nnus-summary-header
               :title title
               :ephemeral eph
               :pending pend
               :status stat)
         rows-block
         (list :type 'nnus-summary-footer
               :text footer))))))

;;;; Optimistic Local Mark & Active-Article Updates

(defun nnus-summary-viewport--find-visible-root (rows rel-idx)
  "Return index of the owning `depth == 0' root for REL-IDX in ROWS."
  (let ((i rel-idx))
    (while (and (> i 0) (> (aref (aref rows i) 1) 0))
      (setq i (1- i)))
    (and (>= i 0) (= (aref (aref rows i) 1) 0) i)))

(defun nnus-summary-viewport--adjust-thread-meta
    (tmeta rows rel-idx old-mf new-mf)
  "Adjust cached TMETA entry for owning root of REL-IDX in ROWS.
Returns the owning root index if modified, or nil."
  (when (and (vectorp tmeta) (= (length tmeta) (length rows)))
    (let* ((old-u (if (/= (logand old-mf nnus-mflag-unread) 0) 1 0))
           (new-u (if (/= (logand new-mf nnus-mflag-unread) 0) 1 0))
           (old-t (if (/= (logand old-mf nnus-mflag-ticked) 0) 1 0))
           (new-t (if (/= (logand new-mf nnus-mflag-ticked) 0) 1 0))
           (du (- new-u old-u)))
      (when (or (/= du 0) (/= old-t new-t))
        (when-let* ((root-i
                     (nnus-summary-viewport--find-visible-root
                      rows rel-idx))
                    (entry (aref tmeta root-i)))
          (when (vectorp entry)
            (let ((next-u (max 0 (+ (aref entry 0) du)))
                  (next-t (if (> new-t 0)
                              1
                            (if (and (= old-t 1) (= new-t 0))
                                (let ((j root-i)
                                      (any 0)
                                      (n (length rows)))
                                  (while (and (< j n)
                                              (or (= j root-i)
                                                  (> (aref (aref rows j)
                                                           1)
                                                     0)))
                                    (when (/= (logand
                                               (aref (aref rows j) 3)
                                               nnus-mflag-ticked)
                                              0)
                                      (setq any 1))
                                    (setq j (1+ j)))
                                  any)
                              (aref entry 2)))))
              (aset tmeta root-i (vector next-u (aref entry 1) next-t))
              root-i)))))))

(defun nnus-summary-apply-local-mflags (aids fn)
  "Apply FN to `mflags' of rows matching AIDS and repaint visible rows.
AIDS is a vector or list of `aid' integers, or `all' for every row.
Updates owning Thread Head counts when unread or ticked marks change."
  (let* ((st (nnus-summary-st))
         (aid-table
          (unless (eq aids 'all)
            (let ((ht (make-hash-table :test 'eql)))
              (seq-doseq (a aids)
                (puthash a t ht))
              ht)))
         (threaded-p (eq (nnus-summary-effective-layout) 'thread))
         (dirty-rels nil))
    (dolist (slice (nnus-summary-s-window-cache st))
      (let ((srows (plist-get slice :rows))
            (stmeta (plist-get slice :thread-meta)))
        (dotimes (i (length srows))
          (let* ((r (aref srows i))
                 (a (nnus-summary-row-aid r)))
            (when (or (eq aids 'all) (gethash a aid-table))
              (let* ((old-mf (aref r 3))
                     (new-mf (funcall fn old-mf)))
                (aset r 3 new-mf)
                (when threaded-p
                  (nnus-summary-viewport--adjust-thread-meta
                   stmeta srows i old-mf new-mf))))))))
    (let ((vtmeta (nnus-summary-s-thread-meta st)))
      (dotimes (i (length nnus-summary-rows))
        (let* ((r (aref nnus-summary-rows i))
               (a (nnus-summary-row-aid r)))
          (when (or (eq aids 'all) (gethash a aid-table))
            (let* ((old-mf (aref r 3))
                   (new-mf (funcall fn old-mf)))
              (aset r 3 new-mf)
              (cl-pushnew i dirty-rels)
              (when threaded-p
                (when-let* ((root-i
                             (nnus-summary-viewport--adjust-thread-meta
                              vtmeta nnus-summary-rows i
                              old-mf new-mf)))
                  (cl-pushnew root-i dirty-rels))
                (when (null vtmeta)
                  (when-let* ((root-i
                               (nnus-summary-viewport--find-visible-root
                                nnus-summary-rows i)))
                    (cl-pushnew root-i dirty-rels)))))))))
    (cond
     ((null dirty-rels) nil)
     ((<= (length dirty-rels) 8)
      (let ((ok t))
        (dolist (rel (sort dirty-rels #'<))
          (unless (nnus-summary-repaint-row rel)
            (setq ok nil)))
        (unless ok
          (unless (nnus-summary-refresh-viewport-in-place)
            (nnus-summary-refresh-buffer (current-buffer))))))
     (t
      (unless (nnus-summary-refresh-viewport-in-place)
        (nnus-summary-refresh-buffer (current-buffer)))
      (nnus-summary-goto-index nnus-summary-anchor-index)))))

(defun nnus-summary-set-active-article (aid &optional no-history)
  "Set the active reading article to AID and repaint old and new rows.
When NO-HISTORY is nil, push the previous active article onto history."
  (let ((old nnus-summary-current-article))
    (unless no-history
      (when (and old (not (eql old aid)))
        (let ((st (nnus-summary-st)))
          (push old (nnus-summary-s-article-history st))
          (when (> (length (nnus-summary-s-article-history st)) 256)
            (setcdr (nthcdr 255 (nnus-summary-s-article-history st))
                    nil)))))
    (setq nnus-summary-current-article aid)
    (unless (eql old aid)
      (dotimes (i (length nnus-summary-rows))
        (let ((row-aid (nnus-summary-row-aid (aref nnus-summary-rows i))))
          (when (or (eql row-aid old) (eql row-aid aid))
            (nnus-summary-repaint-row i)))))))

;;;; 3-Window Local Prefetch Cache & Anchor-Centric Viewport Packing

(defun nnus-summary-viewport--estimate-banner-lines ()
  "Return estimated visual line count for active top banners."
  (let ((banners (nnus-summary-active-banners)))
    (if (null banners)
        0
      (let* ((win (get-buffer-window (current-buffer) t))
             (w (if (window-live-p win)
                    (max 36 (1- (window-body-width win)))
                  80))
             (inner (max 16 (- w 4)))
             (cnt 0))
        (dolist (bn banners cnt)
          (setq cnt (+ cnt (length
                            (split-string
                             (nnus-render-wrap-text (cdr bn) inner)
                             "\n")))))))))

(defun nnus-summary-viewport--pack-slice-bounds
    (s-rows s-start view-start avail-lines target-index)
  "Compute `(REL-BEG . REL-END)' packing S-ROWS within AVAIL-LINES.
S-START is the snapshot index of `S-ROWS[0]'; VIEW-START is the
desired top index.  Anchors around TARGET-INDEX so TARGET-INDEX stays
visible even on multi-line layouts or at the bottom of the snapshot."
  (let* ((s-len (length s-rows))
         (layout (nnus-summary-effective-layout))
         (win (get-buffer-window (current-buffer) t))
         (graphic-p (display-graphic-p
                     (and (window-live-p win) (window-frame win))))
         (ep nnus-summary-entry-padding)
         (ip nnus-summary-thread-inner-padding)
         (ep-eff (if (and graphic-p (numberp ep) (> ep 0))
                     (+ ep 0.06)
                   0.0))
         (ip-eff (if (and graphic-p (numberp ip) (> ip 0))
                     (+ ip 0.06)
                   0.0)))
    (if (= s-len 0)
        (cons 0 0)
      (cl-labels
          ((base-h (k)
             (let* ((r (aref s-rows k))
                    (d (aref r 1))
                    (col (/= (logand (aref r 2)
                                     nnus-tflag-collapsed)
                             0)))
               (pcase layout
                 ('two-line 2.0)
                 ('single-line 1.0)
                 (_ (if (and (= d 0) (not col)) 2.0 1.0)))))
           (gap-h (k)
             (if (and (eq layout 'thread)
                      (> (aref (aref s-rows k) 1) 0))
                 ip-eff
               ep-eff)))
        (let* ((t-rel (max 0 (min (1- s-len) (- target-index s-start))))
               (lo (max 0 (min t-rel (- view-start s-start))))
               (budget (max 1.0 (float avail-lines)))
               (used (base-h lo))
               (i (1+ lo)))
          (while (<= i t-rel)
            (setq used (+ used (gap-h i) (base-h i))
                  i (1+ i)))
          (while (and (< lo t-rel) (> used budget))
            (setq used (- used (base-h lo) (gap-h (1+ lo)))
                  lo (1+ lo)))
          (let ((hi (1+ t-rel))
                (done nil))
            (while (and (< hi s-len) (not done))
              (let ((h (+ (gap-h hi) (base-h hi))))
                (if (<= (+ used h) budget)
                    (setq used (+ used h)
                          hi (1+ hi))
                  (setq done t))))
            (when (= hi s-len)
              (let ((back-done nil))
                (while (and (> lo 0) (not back-done))
                  (let ((h (+ (base-h (1- lo)) (gap-h lo))))
                    (if (<= (+ used h) budget)
                        (setq used (+ used h)
                              lo (1- lo))
                      (setq back-done t))))))
            (cons lo hi)))))))

(defun nnus-summary-viewport--avail-visual-lines (page-h blines)
  "Return available visual line budget for PAGE-H minus BLINES.
On graphic frames when PAGE-H matches the live window height, uses
exact pixel height divided by `frame-char-height' (with a small
safety margin) so the viewport fills the window without overflowing."
  (let* ((win (get-buffer-window (current-buffer) t))
         (frame (and (window-live-p win) (window-frame win)))
         (base (max 2 (- (max 4 page-h) blines))))
    (if (and frame (display-graphic-p frame)
             (eql page-h (nnus-summary-page-height)))
        (let* ((ch (max 1 (frame-char-height frame)))
               (px (window-body-height win t))
               (chrome (if nnus-ui-use-header-line 0 2))
               (exact (- (/ (float px) (float ch))
                         chrome blines 0.1)))
          (max 2.0 exact))
      base)))

(defun nnus-summary-viewport--try-scroll-down (old-start old-rows)
  "Incrementally scroll down when OLD-START/OLD-ROWS overlap new slice.
Returns non-nil on O(1) incremental update; nil requests full repaint."
  (let* ((st (nnus-summary-st))
         (delta (- nnus-summary-start-index old-start))
         (old-n (length old-rows))
         (new-n (length nnus-summary-rows))
         (keep (and (> delta 0) (< delta old-n)
                    (min (- old-n delta) new-n)))
         (old-spans (nnus-summary-s-row-spans st))
         (rw (nnus-summary-s-rows-widget st))
         (win (get-buffer-window (current-buffer) t))
         (w (and (window-live-p win) (max 0 (1- (window-body-width win)))))
         (r-from (and rw (widget-get rw :from)))
         (r-to (and rw (widget-get rw :to)))
         (rbeg (and (markerp r-from)
                    (eq (marker-buffer r-from) (current-buffer))
                    (marker-position r-from)))
         (rend (and (markerp r-to)
                    (eq (marker-buffer r-to) (current-buffer))
                    (marker-position r-to))))
    (when (and nnus-ui-use-header-line keep (>= keep 4) (<= delta 4)
               (eql (nnus-summary-s-rendered-snap st) nnus-summary-snap)
               (eql (nnus-summary-s-rendered-active-aid st)
                    nnus-summary-current-article)
               (eq (nnus-summary-s-rendered-layout st)
                   nnus-summary-layout-mode)
               (or (not (eq nnus-summary-layout-mode 'threaded))
                   (vectorp (nnus-summary-s-thread-meta st)))
               w (boundp 'textui--last-width) (eql w textui--last-width)
               (eql (nnus-summary-s-banner-lines st) 0)
               rbeg rend (vectorp old-spans) (= (length old-spans) old-n)
               (nnus-summary-scroll-overlap-p
                old-rows nnus-summary-rows delta keep))
      (let* ((ctx (nnus-summary-build-format-ctx w))
             (lw (nnus-summary-s-leading-w st)))
        (when (and (null (plist-get ctx :banners))
                   (eql lw (nnus-summary-format-leading-w ctx)))
          (let* ((inhibit-read-only t)
                 (inhibit-modification-hooks t)
                 (buffer-undo-list t)
                 (sp-first (aref old-spans delta))
                 (r0 (nnus-summary-format-row-cached ctx 0 lw))
                 (shift (- (length (car r0)) (aref sp-first 1)))
                 (new-spans (make-vector new-n nil)))
            (delete-region rbeg (+ rbeg (aref sp-first 1)))
            (goto-char rbeg)
            (insert (car r0))
            (aset new-spans 0 (cdr r0))
            (let ((j 1))
              (while (< j keep)
                (aset new-spans j
                      (nnus-summary-shift-span
                       (aref old-spans (+ delta j)) shift))
                (setq j (1+ j))))
            (let* ((tail-pos (+ rbeg (aref (aref new-spans (1- keep)) 1)))
                   (cur-end (+ rend shift)))
              (when (< tail-pos cur-end)
                (delete-region tail-pos cur-end))
              (goto-char tail-pos)
              (let ((j keep)
                    (off (- tail-pos rbeg)))
                (while (< j new-n)
                  (let ((ent (nnus-summary-format-row-cached ctx j lw)))
                    (insert (car ent))
                    (aset new-spans j
                          (nnus-summary-shift-span (cdr ent) off))
                    (setq off (+ off (length (car ent)))
                          j (1+ j))))
                (set-marker r-from rbeg)
                (set-marker r-to (+ rbeg off))
                (setf (nnus-summary-s-row-spans st) new-spans
                      (nnus-summary-s-pending-render st) nil)))
            (nnus-summary-sync-current-overlay)
            (buffer-disable-undo)
            t))))))

(defun nnus-summary-apply-slice
    (slice view-start page-h target-index)
  "Render SLICE packed into PAGE-H visual lines around TARGET-INDEX.
VIEW-START hints the desired top snapshot index.  Maintains the
four-argument signature for external tests and differential harnesses."
  (let* ((st (nnus-summary-st))
         (old-start nnus-summary-start-index)
         (old-rows nnus-summary-rows)
         (total (plist-get slice :total))
         (s-start (plist-get slice :start))
         (s-rows (plist-get slice :rows))
         (s-guides (plist-get slice :guides))
         (s-origins (plist-get slice :origins)))
    (when (plist-member slice :writeback-pending)
      (setf (nnus-summary-s-writeback-pending st)
            (or (plist-get slice :writeback-pending) 0)))
    (when (plist-member slice :writeback-failed)
      (setf (nnus-summary-s-writeback-failed st)
            (or (plist-get slice :writeback-failed) 0)))
    (when (plist-member slice :like-fallback)
      (setf (nnus-summary-s-search-like-fallback st)
            (and (plist-get slice :like-fallback) t)))
    (let* ((blines (nnus-summary-viewport--estimate-banner-lines))
           (avail (nnus-summary-viewport--avail-visual-lines
                   page-h blines))
           (bounds (nnus-summary-viewport--pack-slice-bounds
                    s-rows s-start view-start avail target-index))
           (rel-beg (car bounds))
           (rel-end (cdr bounds))
           (clamped-start (+ s-start rel-beg))
           (vis-rows (cl-subseq s-rows rel-beg rel-end))
           (vis-n (length vis-rows))
           (vis-guides (if (and (vectorp s-guides)
                                (>= (length s-guides) rel-end))
                           (cl-subseq s-guides rel-beg rel-end)
                         (make-vector vis-n "")))
           (vis-origins (nnus-summary-subseq-opt
                         s-origins rel-beg rel-end))
           (clamped-target
            (if (> vis-n 0)
                (max clamped-start
                     (min target-index (+ clamped-start vis-n -1)))
              0)))
      (setf nnus-summary-total total
            nnus-summary-start-index clamped-start
            nnus-summary-rows vis-rows
            (nnus-summary-s-guides st) vis-guides
            nnus-summary-origins vis-origins
            (nnus-summary-s-thread-meta st)
            (nnus-summary-subseq-opt
             (plist-get slice :thread-meta) rel-beg rel-end)
            (nnus-summary-s-labels st)
            (nnus-summary-subseq-opt
             (plist-get slice :labels) rel-beg rel-end)
            (nnus-summary-s-recipients st)
            (nnus-summary-subseq-opt
             (plist-get slice :recipients) rel-beg rel-end)
            (nnus-summary-s-revisions st)
            (nnus-summary-subseq-opt
             (plist-get slice :revisions) rel-beg rel-end)
            (nnus-summary-s-updated st)
            (nnus-summary-subseq-opt
             (plist-get slice :updated) rel-beg rel-end)
            (nnus-summary-s-rsv st)
            (nnus-summary-subseq-opt
             (plist-get slice :rsv) rel-beg rel-end)
            (nnus-summary-s-last-page-h st) page-h
            nnus-summary-anchor-index clamped-target
            nnus-summary-anchor-aid
            (when (> vis-n 0)
              (nnus-summary-row-aid
               (aref vis-rows (- clamped-target clamped-start)))))
      (unless (or (nnus-summary-viewport--try-scroll-down
                   old-start old-rows)
                  (nnus-summary-refresh-viewport-in-place))
        (nnus-summary-refresh-buffer (current-buffer)))
      (nnus-summary-goto-index clamped-target))))

(cl-defun nnus-summary-fetch-and-cache
    (&key anchor artnum at prev-index before after)
  "Fetch a window slice from `nnusd', cache it, and return slice plist.
ANCHOR, ARTNUM, AT, PREV-INDEX, BEFORE, and AFTER map directly to
the corresponding `view.window' RPC parameters."
  (let* ((page-h (nnus-summary-page-height))
         (bef (or before page-h))
         (aft (or after (* 2 page-h)))
         (params (list :view nnus-summary-view
                       :snap nnus-summary-snap
                       :before bef
                       :after aft)))
    (when anchor
      (setq params (plist-put params :anchor anchor)))
    (when artnum
      (setq params (plist-put params :artnum artnum)))
    (when at
      (setq params (plist-put params :at at)))
    (when prev-index
      (setq params (plist-put params :prev_index prev-index)))
    (let* ((res (nnus-summary-rpc-with-snap-retry
                 "view.window" params))
           (snap (plist-get res :snap))
           (rows (or (plist-get res :rows) []))
           (guides (or (plist-get res :guides) []))
           (origins (plist-get res :origins))
           (total (or (plist-get res :total) 0))
           (idx (or (plist-get res :index) 0))
           (anc (plist-get res :anchor))
           (s-start
            (or (plist-get res :start_index)
                (max 0 (- idx
                          (or (cl-position
                               anc rows
                               :key #'nnus-summary-row-aid)
                              0)))))
           (slice (list :snap snap
                        :start s-start
                        :end (+ s-start (length rows))
                        :index idx
                        :anchor anc
                        :total total
                        :fallback (eq (plist-get res :fallback) t)
                        :rows rows
                        :guides guides
                        :origins origins
                        :thread-meta (plist-get res :thread_meta)
                        :labels (plist-get res :labels)
                        :recipients (plist-get res :recipients)
                        :revisions (plist-get res :revisions)
                        :updated (plist-get res :updated)
                        :rsv (plist-get res :rsv)
                        :writeback-pending
                        (or (plist-get res :writeback_pending) 0)
                        :writeback-failed
                        (or (plist-get res :writeback_failed) 0)
                        :like-fallback
                        (eq (plist-get res :like_fallback) t))))
      (setq nnus-summary-snap snap
            nnus-summary-total total)
      (nnus-summary-cache-put slice nnus-summary--cache-limit)
      slice)))

(defun nnus-summary-refresh-visible ()
  "Clear local window cache and redraw current viewport from `nnusd'."
  (let ((st (nnus-summary-st)))
    (setf (nnus-summary-s-window-cache st) nil
          (nnus-summary-s-row-cache-sig st) nil))
  (when (> nnus-summary-total 0)
    (let* ((page-h (nnus-summary-page-height))
           (screen-row (max 0 (- nnus-summary-anchor-index
                                 nnus-summary-start-index)))
           (slice
            (if nnus-summary-anchor-aid
                (nnus-summary-fetch-and-cache
                 :anchor nnus-summary-anchor-aid
                 :prev-index nnus-summary-anchor-index
                 :before page-h
                 :after (* 2 page-h))
              (nnus-summary-fetch-and-cache
               :at "first"
               :before 0
               :after (* 2 page-h))))
           (idx (plist-get slice :index)))
      (nnus-summary-apply-slice
       slice (max 0 (- idx screen-row)) page-h idx))))

(defun nnus-summary-show-index (target-index &optional screen-row)
  "Display global TARGET-INDEX, placing it near logical SCREEN-ROW."
  (let* ((st (nnus-summary-st))
         (total nnus-summary-total)
         (page-h (nnus-summary-page-height))
         (vis-n (nnus-summary-visible-count)))
    (if (<= total 0)
        (progn
          (setf nnus-summary-rows []
                (nnus-summary-s-guides st) []
                nnus-summary-origins nil
                (nnus-summary-s-thread-meta st) nil
                (nnus-summary-s-labels st) nil
                (nnus-summary-s-recipients st) nil
                (nnus-summary-s-revisions st) nil
                (nnus-summary-s-updated st) nil
                (nnus-summary-s-rsv st) nil
                (nnus-summary-s-row-spans st) []
                nnus-summary-start-index 0
                nnus-summary-anchor-index 0
                nnus-summary-anchor-aid nil)
          (nnus-summary-refresh-buffer (current-buffer)))
      (let* ((clamped (max 0 (min (1- total) target-index)))
             (desired-start
              (if screen-row
                  (max 0 (min clamped (- clamped screen-row)))
                (cond
                 ((< clamped nnus-summary-start-index) clamped)
                 ((>= clamped (+ nnus-summary-start-index vis-n))
                  (max 0 (- clamped (max 0 (1- vis-n)))))
                 (t nnus-summary-start-index))))
             (desired-end (min total (+ desired-start
                                        (max vis-n page-h 1))))
             (cached (nnus-summary-cache-find
                      nnus-summary-snap desired-start desired-end
                      clamped)))
        (if cached
            (nnus-summary-apply-slice
             cached desired-start page-h clamped)
          (let* ((n (length nnus-summary-rows))
                 (edge-aid
                  (cond
                   ((= n 0) nnus-summary-anchor-aid)
                   ((>= clamped (+ nnus-summary-start-index n))
                    (nnus-summary-row-aid
                     (aref nnus-summary-rows (1- n))))
                   ((< clamped nnus-summary-start-index)
                    (nnus-summary-row-aid
                     (aref nnus-summary-rows 0)))
                   (t nnus-summary-anchor-aid)))
                 (edge-idx
                  (cond
                   ((= n 0) nnus-summary-anchor-index)
                   ((>= clamped (+ nnus-summary-start-index n))
                    (+ nnus-summary-start-index (1- n)))
                   ((< clamped nnus-summary-start-index)
                    nnus-summary-start-index)
                   (t nnus-summary-anchor-index)))
                 (delta (- clamped edge-idx))
                 (before (if (< delta 0)
                             (+ (- delta) page-h)
                           page-h))
                 (after (if (> delta 0)
                            (+ delta (* 2 page-h))
                          (* 2 page-h)))
                 (slice
                  (cond
                   ((= clamped 0)
                    (nnus-summary-fetch-and-cache
                     :at "first" :before 0 :after (* 2 page-h)))
                   ((= clamped (1- total))
                    (nnus-summary-fetch-and-cache
                     :at "last" :before (* 2 page-h) :after 0))
                   (t
                    (nnus-summary-fetch-and-cache
                     :anchor edge-aid
                     :prev-index clamped
                     :before before
                     :after after)))))
            (nnus-summary-apply-slice
             slice desired-start page-h clamped)))))))

(defun nnus-summary-adopt-snap
    (next-snap &optional keep-screen-row anchor-override in-place)
  "Switch active snapshot to NEXT-SNAP, preserving current anchor.
When KEEP-SCREEN-ROW is non-nil, keep the anchor on its current
screen row.  When ANCHOR-OVERRIDE is non-nil, anchor at that `aid'.
When IN-PLACE is non-nil, keep existing block widgets so the
viewport updates in place without a full `textui-refresh'."
  (let* ((st (nnus-summary-st))
         (anchor (or anchor-override nnus-summary-anchor-aid))
         (prev-idx nnus-summary-anchor-index)
         (screen-row
          (and keep-screen-row
               (max 0 (- nnus-summary-anchor-index
                         nnus-summary-start-index))))
         (page-h (nnus-summary-page-height))
         (vis-n (nnus-summary-visible-count)))
    (setf nnus-summary-snap next-snap
          nnus-summary-snap-next nil
          nnus-summary-pending-new 0
          (nnus-summary-s-window-cache st) nil
          (nnus-summary-s-row-cache-sig st) nil)
    (unless in-place
      (setf (nnus-summary-s-rows-widget st) nil
            (nnus-summary-s-footer-widget st) nil))
    (let* ((slice
            (if anchor
                (nnus-summary-fetch-and-cache
                 :anchor anchor
                 :prev-index prev-idx
                 :before page-h
                 :after (* 2 page-h))
              (nnus-summary-fetch-and-cache
               :at "first-unread"
               :before page-h
               :after (* 2 page-h))))
           (idx (plist-get slice :index))
           (start (if screen-row
                      (max 0 (- idx screen-row))
                    (max 0 (- idx (/ vis-n 4))))))
      (nnus-summary-apply-slice slice start page-h idx)
      (when in-place
        (unless (nnus-summary-repaint-header)
          (nnus-summary-refresh-buffer (current-buffer)))))))

;;;; Resize Debounce, Virtual Motion, Marks RPC, and Async Ops

(defun nnus-summary-on-resize (&optional _frame)
  "Debounced handler for Summary window size changes."
  (when (timerp (nnus-summary-s-resize-timer (nnus-summary-st)))
    (cancel-timer (nnus-summary-s-resize-timer (nnus-summary-st))))
  (let ((buf (current-buffer)))
    (setf (nnus-summary-s-resize-timer (nnus-summary-st))
          (run-at-time
           0.05 nil
           (lambda ()
             (when (buffer-live-p buf)
               (with-current-buffer buf
                 (let ((st (nnus-summary-st)))
                   (setf (nnus-summary-s-resize-timer st) nil)
                   (when (and nnus-summary-view
                              (> nnus-summary-total 0))
                     (let* ((win (get-buffer-window buf t))
                            (w (and (window-live-p win)
                                    (max 0 (1- (window-body-width
                                                win)))))
                            (page-h (nnus-summary-page-height)))
                       (when (or (not (eql page-h
                                           (nnus-summary-s-last-page-h
                                            st)))
                                 (not (and (boundp 'textui--last-width)
                                           (eql w textui--last-width))))
                         (let ((row (max 0 (- nnus-summary-anchor-index
                                              nnus-summary-start-index))))
                           (nnus-summary-show-index
                            nnus-summary-anchor-index row)))))))))))))

(defun nnus-summary-next-line (&optional n)
  "Move down N logical articles in `*nnus-summary*', fetching slices.
With numeric prefix N, step N articles (backward when negative).
Honors `nnus-summary-scroll-margin' relative to the visible logical
article count."
  (interactive "p")
  (when (> nnus-summary-total 0)
    (let* ((step (or n 1))
           (cur (or (nnus-summary-index-at-point)
                    nnus-summary-anchor-index))
           (target (max 0 (min (1- nnus-summary-total)
                               (+ cur step))))
           (vis-n (nnus-summary-visible-count))
           (margin (min (max 0 nnus-summary-scroll-margin)
                        (/ (max 0 (1- vis-n)) 2)))
           (win-end (+ nnus-summary-start-index
                       (length nnus-summary-rows))))
      (cond
       ((and (> step 0)
             (> margin 0)
             (< win-end nnus-summary-total)
             (>= target (- win-end margin)))
        (nnus-summary-show-index target (max 0 (- vis-n 1 margin))))
       ((and (< step 0)
             (> margin 0)
             (> nnus-summary-start-index 0)
             (< target (+ nnus-summary-start-index margin)))
        (nnus-summary-show-index target margin))
       ((nnus-summary-goto-index target)
        nil)
       (t
        (nnus-summary-show-index target))))))

(defun nnus-summary-previous-line (&optional n)
  "Move up N logical articles in `*nnus-summary*', fetching slices.
With numeric prefix N, step backward N articles."
  (interactive "p")
  (nnus-summary-next-line (- (or n 1))))

(defun nnus-summary-step-nav (dir pred count &optional quiet)
  "Jump point via `view.next' in DIR matching PRED by COUNT.
Returns the target `aid' when found, or nil if none exists.  When
QUIET is non-nil, suppress the no-more-articles message."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let* ((n (max 1 (abs (or count 1))))
         (eff-dir (if (< (or count 1) 0) (- dir) dir))
         (params (list :view nnus-summary-view
                       :snap nnus-summary-snap
                       :dir eff-dir
                       :pred pred
                       :n n)))
    (when nnus-summary-anchor-aid
      (setq params (plist-put params :from nnus-summary-anchor-aid)))
    (let* ((res (nnus-summary-rpc-with-snap-retry "view.next" params))
           (aid (plist-get res :article_id))
           (idx (plist-get res :index)))
      (if (and aid idx)
          (progn
            (unless (nnus-summary-goto-index idx)
              (nnus-summary-show-index
               idx (/ (nnus-summary-visible-count) 3)))
            aid)
        (unless quiet
          (message "No more %s articles" pred))
        nil))))

(defun nnus-summary-apply-marks
    (op targets &optional scope include-protected unread-only)
  "Call `marks.apply' for OP and TARGETS, syncing local rows and header.
SCOPE, INCLUDE-PROTECTED, and UNREAD-ONLY pass optional RPC modifiers.
Returns the daemon response plist."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary-view
                      :op op)))
    (when targets
      (setq params (plist-put params :targets targets)))
    (when scope
      (setq params (plist-put params :scope scope)))
    (when include-protected
      (setq params (plist-put params :include_protected t)))
    (when unread-only
      (setq params (plist-put params :unread_only t)))
    (let* ((res (car (nnus-ipc-call "marks.apply" params)))
           (unread (plist-get res :unread))
           (resolved (or (plist-get res :resolved) []))
           (pcount (plist-get res :process_count))
           (prev-pcount nnus-summary-process-count))
      (when (integerp unread)
        (setq nnus-summary-unread unread))
      (when (integerp pcount)
        (setq nnus-summary-process-count pcount))
      (if (and (> prev-pcount 0) (eql nnus-summary-process-count 0))
          (nnus-summary-apply-local-mflags
           resolved
           (lambda (mf)
             (logand (nnus-summary-mflags-for-op mf op)
                     (lognot nnus-mflag-processable))))
        (nnus-summary-apply-local-mflags
         resolved
         (lambda (mf) (nnus-summary-mflags-for-op mf op))))
      (unless (nnus-summary-repaint-header)
        (nnus-summary-refresh-buffer (current-buffer))
        (nnus-summary-goto-index nnus-summary-anchor-index))
      (when (/= prev-pcount nnus-summary-process-count)
        (nnus-summary-repaint-footer))
      res)))

(defun nnus-summary-process-rpc
    (op &optional targets pattern field unmark backward)
  "Call `view.process' for OP and optional TARGETS/PATTERN/FIELD.
UNMARK and BACKWARD control regexp unmarking and reverse match order.
Returns the daemon response plist."
  (unless nnus-summary-view
    (user-error "No active summary view"))
  (let ((params (list :view nnus-summary-view :op op)))
    (when targets
      (setq params (plist-put params :targets targets)))
    (when pattern
      (setq params (plist-put params :pattern pattern)))
    (when field
      (setq params (plist-put params :field field)))
    (when unmark
      (setq params (plist-put params :unmark t)))
    (when backward
      (setq params (plist-put params :backward t)))
    (let* ((res (car (nnus-ipc-call "view.process" params)))
           (cnt (or (plist-get res :count) 0)))
      (setq nnus-summary-process-count cnt)
      (nnus-summary-repaint-footer)
      res)))

(defun nnus-summary-run-view-op-async
    (method params status on-ok err-fallback)
  "Dispatch view RPC METHOD with PARAMS asynchronously for current view.
Displays STATUS while running, runs ON-OK with the decoded result when
the view and sequence still match, or logs ERR-FALLBACK on RPC error."
  (let* ((buf (current-buffer))
         (vid nnus-summary-view)
         (seq (nnus-summary-s-view-op-seq (nnus-summary-st))))
    (setq nnus-summary-status status)
    (nnus-summary-repaint-header)
    (nnus-ipc-call-async
     method params
     (lambda (res _blob)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary-view buf))
                  (eql seq (nnus-summary-s-view-op-seq
                            (nnus-summary-st buf))))
         (with-current-buffer buf
           (setq nnus-summary-status nil)
           (funcall on-ok res))))
     (lambda (err)
       (when (and (buffer-live-p buf)
                  (eql vid (buffer-local-value
                            'nnus-summary-view buf))
                  (eql seq (nnus-summary-s-view-op-seq
                            (nnus-summary-st buf))))
         (with-current-buffer buf
           (setq nnus-summary-status nil)
           (nnus-summary-repaint-header)
           (message "nnus: %s"
                    (or (plist-get err :msg)
                        (plist-get err :code)
                        err-fallback))))))
    nil))

(defun nnus-summary-set-job-status (job status)
  "Record active background JOB and banner STATUS in `*nnus-summary*'."
  (setq nnus-summary-sync-job job
        nnus-summary-status status)
  (nnus-summary-repaint-header))

(provide 'nnus-summary-viewport)
;;; nnus-summary-viewport.el ends here
