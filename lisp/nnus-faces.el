;;; nnus-faces.el --- Semantic faces for nnus -*- lexical-binding: t; -*-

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

;; Theme-neutral semantic face definitions for all nnus buffers
;; (`*nnus-group*', `*nnus-server*', `*nnus-browse*',
;; `*nnus-summary*', `*nnus-article*', and `*nnus-category*').
;; Every face inherits strictly from core Emacs `faces.el' faces
;; without hardcoded RGB colors or Gnus face inheritance so light and
;; dark themes work out of the box.

;;; Code:

(require 'nnus-util)

;;;; 8-Tier Theme-Neutral Semantic Primitives

(defface nnus-ui-accent
  '((t :inherit font-lock-keyword-face))
  "Semantic accent foreground face derived from the active theme."
  :group 'nnus-faces)

(defface nnus-ui-attention
  '((t :inherit warning))
  "Semantic attention face for highlighted marks and alerts."
  :group 'nnus-faces)

(defface nnus-ui-info
  '((t :inherit font-lock-type-face))
  "Semantic informational face for protocol and metadata badges."
  :group 'nnus-faces)

(defface nnus-ui-muted
  '((t :inherit shadow))
  "Semantic muted face for secondary counts, dates, and guides."
  :group 'nnus-faces)

(defface nnus-ui-negative
  '((t :inherit error))
  "Semantic negative face for errors and denied server states."
  :group 'nnus-faces)

(defface nnus-ui-neutral
  '((t :inherit default))
  "Semantic neutral foreground face for regular list entries."
  :group 'nnus-faces)

(defface nnus-ui-positive
  '((t :inherit success))
  "Semantic positive face for open, signed, and persistent states."
  :group 'nnus-faces)

(defface nnus-ui-warning
  '((t :inherit (bold warning)))
  "Semantic strong warning face for encrypted or urgent notices."
  :group 'nnus-faces)

;;;; Header-Line, Surface, and Badge Faces

(defface nnus-header-line-action
  '((t :inherit (bold nnus-ui-accent)))
  "Face for the leading view badge in sticky nnus header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-info
  '((t :inherit bold))
  "Face for primary group or view context in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-extra
  '((t :inherit nnus-ui-info))
  "Face for filter, limit, or sync status in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-action-label
  '((t :inherit (bold font-lock-function-name-face)))
  "Face for action prefixes such as `Update:' in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-action-value
  '((t :inherit font-lock-constant-face))
  "Face for action timestamps and totals in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-info-label
  '((t :inherit (bold font-lock-keyword-face)))
  "Face for context prefixes such as `Group:' in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-info-value
  '((t :inherit (bold italic font-lock-string-face)))
  "Face for primary group, query, or path names in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-unread
  '((t :inherit (bold nnus-ui-accent)))
  "Face for unread counts in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-header-line-stats
  '((t :inherit nnus-ui-muted))
  "Face for right-aligned counts and progress in sticky header-lines."
  :group 'nnus-faces)

(defface nnus-surface-card
  '((t))
  "Subtle card surface face optionally tinted on graphic frames."
  :group 'nnus-faces)

(defface nnus-surface-separator
  '((t :inherit nnus-ui-muted))
  "Face for horizontal card rules and section separators."
  :group 'nnus-faces)

(defface nnus-group-protocol
  '((t :inherit nnus-ui-info))
  "Face for protocol source badges in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-summary-badge-attachment
  '((t :inherit nnus-ui-info))
  "Face for attachment badges in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-badge-patch
  '((t :inherit font-lock-constant-face))
  "Face for diff and patch badges in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-badge-signed
  '((t :inherit nnus-ui-positive))
  "Face for cryptographically signed badges in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-badge-encrypted
  '((t :inherit nnus-ui-attention))
  "Face for encrypted article badges in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-badge-error
  '((t :inherit (bold error)))
  "Face for error badges such as failed write-back or bad signatures."
  :group 'nnus-faces)

(defface nnus-summary-banner-warning
  '((((type graphic)) :inherit (nnus-surface-card nnus-ui-warning))
    (t :inherit (header-line nnus-ui-warning)))
  "Face for soft-wrapped warning banners in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-banner-error
  '((((type graphic)) :inherit (nnus-surface-card error))
    (t :inherit (header-line error)))
  "Face for soft-wrapped error banners in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-article-header-card
  '((t))
  "Subtle surface band face for RFC 5322 header cards on GUI."
  :group 'nnus-faces)

(defface nnus-article-attachment-pill
  '((t :inherit (nnus-surface-card nnus-ui-info)))
  "Face for clickable attachment pills in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-header
  '((t :inherit bold))
  "Face for nnus view header titles."
  :group 'nnus-faces)

(defface nnus-header-status
  '((t :inherit shadow))
  "Face for secondary status text in nnus headers."
  :group 'nnus-faces)

(defface nnus-group-unread
  '((t :inherit bold))
  "Face for subscribed groups with unread articles."
  :group 'nnus-faces)

(defface nnus-group-read
  '((t :inherit default))
  "Face for subscribed groups with no unread articles."
  :group 'nnus-faces)

(defface nnus-group-ticked
  '((t :inherit warning))
  "Face for groups containing ticked articles."
  :group 'nnus-faces)

(defface nnus-group-process
  '((t :inherit (bold warning)))
  "Face for session process mark indicators in the group buffer."
  :group 'nnus-faces)

(defface nnus-group-empty
  '((t :inherit shadow))
  "Face for empty groups."
  :group 'nnus-faces)

(defface nnus-group-unsubscribed
  '((t :inherit (italic shadow)))
  "Face for unsubscribed groups."
  :group 'nnus-faces)

(defface nnus-group-zombie
  '((t :inherit shadow))
  "Face for zombie groups."
  :group 'nnus-faces)

(defface nnus-group-killed
  '((t :inherit (italic shadow) :strike-through t))
  "Face for killed groups."
  :group 'nnus-faces)

(defface nnus-group-current
  '((((type graphic)))
    (t :inherit highlight))
  "Surface face highlighting the focused row in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-group-active
  '((t))
  "Subtle face highlighting the group currently open in Summary."
  :group 'nnus-faces)

(defface nnus-group-active-bar
  '((t :inherit (bold nnus-ui-accent)))
  "Face for the active-Summary left gutter bar in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-group-mail-1
  '((t :inherit (bold nnus-ui-accent)))
  "Face for high-priority Level 1-2 mail groups with unread mail."
  :group 'nnus-faces)

(defface nnus-group-mail-1-empty
  '((t :inherit nnus-ui-accent))
  "Face for high-priority Level 1-2 mail groups with zero unread."
  :group 'nnus-faces)

(defface nnus-group-mail-low
  '((t :inherit (bold default)))
  "Face for Level 3-5 mail groups with unread articles."
  :group 'nnus-faces)

(defface nnus-group-mail-low-empty
  '((t :inherit shadow))
  "Face for Level 3-5 mail groups with zero unread articles."
  :group 'nnus-faces)

(defface nnus-group-news-high
  '((t :inherit (bold nnus-ui-info)))
  "Face for Level 1-2 news, feed, and search groups with unread."
  :group 'nnus-faces)

(defface nnus-group-news-low
  '((t :inherit default))
  "Face for Level 4-5 news and feed groups with unread articles."
  :group 'nnus-faces)

(defface nnus-group-server
  '((t :inherit nnus-ui-muted))
  "Face for server disambiguation suffixes in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-group-meta
  '((t :inherit nnus-ui-muted))
  "Face for two-line group detail metadata in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-group-error
  '((t :inherit (bold error)))
  "Face for group-level and server-level error badges in Group."
  :group 'nnus-faces)

(defface nnus-group-level
  '((t :inherit shadow))
  "Face for group subscription level indicators."
  :group 'nnus-faces)

(defface nnus-group-status
  '((t :inherit shadow))
  "Face for group posting status flags."
  :group 'nnus-faces)

(defface nnus-group-count
  '((t :inherit bold))
  "Face for non-zero unread counts in the group buffer."
  :group 'nnus-faces)

(defface nnus-group-count-zero
  '((t :inherit shadow))
  "Face for zero unread counts in the group buffer."
  :group 'nnus-faces)

(defface nnus-group-description
  '((t :inherit shadow))
  "Face for newsgroup descriptions."
  :group 'nnus-faces)

(defface nnus-topic
  '((t :inherit bold))
  "Face for non-empty topic headers in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-topic-empty
  '((t :inherit shadow))
  "Face for empty topic headers in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-topic-count
  '((t :inherit shadow))
  "Face for topic unread and collapsed counts in `*nnus-group*'."
  :group 'nnus-faces)

(defface nnus-topic-heading
  '((t))
  "Subtle surface band face for top-level topic headers on GUI."
  :group 'nnus-faces)

(defface nnus-topic-sub
  '((t :inherit (bold font-lock-keyword-face)))
  "Face for nested sub-topic headers without a background tint."
  :group 'nnus-faces)

(defface nnus-server-name
  '((t :inherit bold))
  "Face for server names in `*nnus-server*'."
  :group 'nnus-faces)

(defface nnus-server-opened
  '((t :inherit success))
  "Face for opened servers in `*nnus-server*'."
  :group 'nnus-faces)

(defface nnus-server-closed
  '((t :inherit shadow))
  "Face for closed servers in `*nnus-server*'."
  :group 'nnus-faces)

(defface nnus-server-denied
  '((t :inherit (bold warning)))
  "Face for denied servers in `*nnus-server*'."
  :group 'nnus-faces)

(defface nnus-server-error
  '((t :inherit error))
  "Face for errored servers in `*nnus-server*'."
  :group 'nnus-faces)

(defface nnus-server-meta
  '((t :inherit shadow))
  "Face for server protocol kind and group counts."
  :group 'nnus-faces)

(defface nnus-browse-subscribed
  '((t :inherit bold))
  "Face for subscribed groups in `*nnus-browse*'."
  :group 'nnus-faces)

(defface nnus-browse-unsubscribed
  '((t :inherit default))
  "Face for unsubscribed or zombie groups in `*nnus-browse*'."
  :group 'nnus-faces)

(defface nnus-browse-status
  '((t :inherit shadow))
  "Face for active status and article counts in `*nnus-browse*'."
  :group 'nnus-faces)

(defface nnus-summary-unread
  '((t :inherit bold))
  "Face for unread article subjects in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-read
  '((t :inherit default))
  "Face for read article subjects in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-ticked
  '((t :inherit (bold warning)))
  "Face for ticked article lines in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-dormant
  '((t :inherit (italic shadow)))
  "Face for dormant article lines in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-sparse
  '((t :inherit (italic shadow)))
  "Face for sparse placeholder rows in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-persistent
  '((t :inherit success))
  "Face for persistent article markers in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-current
  '((((type graphic)))
    (t :inherit highlight))
  "Surface face highlighting the focused logical entry in Summary."
  :group 'nnus-faces)

(defface nnus-summary-active
  '((t))
  "Subtle face highlighting the row currently shown in Article."
  :group 'nnus-faces)

(defface nnus-summary-active-bar
  '((t :inherit (bold nnus-ui-accent)))
  "Face for the active-article left gutter bar in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-undated
  '((t))
  "Subtle face highlighting Summary entries missing a valid date."
  :group 'nnus-faces)

(defface nnus-summary-thread-unread
  '((t :inherit (bold default)))
  "Face for thread heading subjects with unread articles."
  :group 'nnus-faces)

(defface nnus-summary-thread-read
  '((t :inherit (bold shadow)))
  "Face for fully read thread heading subjects."
  :group 'nnus-faces)

(defface nnus-summary-thread-count-unread
  '((t :inherit (bold nnus-ui-accent)))
  "Face for unread/total counts on threads containing unread rows."
  :group 'nnus-faces)

(defface nnus-summary-thread-count
  '((t :inherit shadow))
  "Face for 0/total counts on fully read threads."
  :group 'nnus-faces)

(defface nnus-summary-author-unread
  '((t :inherit (bold italic default)))
  "Face for author names on unread Summary entries."
  :group 'nnus-faces)

(defface nnus-summary-author-read
  '((t :inherit (italic shadow)))
  "Face for author names on read Summary entries."
  :group 'nnus-faces)

(defface nnus-summary-author-ticked
  '((t :inherit (bold italic warning)))
  "Face for author names on ticked Summary entries."
  :group 'nnus-faces)

(defface nnus-summary-date-unread
  '((t :inherit (bold default)))
  "Face for right-aligned dates on unread Summary entries."
  :group 'nnus-faces)

(defface nnus-summary-date-read
  '((t :inherit shadow))
  "Face for right-aligned dates on read Summary entries."
  :group 'nnus-faces)

(defface nnus-summary-label
  '((t :inherit font-lock-constant-face))
  "Face for keyword and label tags in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-origin
  '((t :inherit nnus-ui-info))
  "Face for origin group names, paths, or feed sources in Summary."
  :group 'nnus-faces)

(defface nnus-summary-expirable
  '((t :inherit (italic warning)))
  "Face for expirable article subjects in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-killed
  '((t :inherit (italic shadow) :strike-through t))
  "Face for killed or canceled article subjects in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-high-unread
  '((t :inherit (bold nnus-ui-accent)))
  "Face for high-scored unread article subjects in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-low-unread
  '((t :inherit (italic shadow)))
  "Face for low-scored unread article subjects in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-mark
  '((t :inherit warning))
  "Face for status mark indicators in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-date
  '((t :inherit shadow))
  "Face for article dates in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-lines
  '((t :inherit shadow))
  "Face for article line counts in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-author
  '((t :inherit default))
  "Face for article authors in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-tree
  '((t :inherit shadow))
  "Face for thread tree guide characters in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-summary-pending
  '((t :inherit (bold warning)))
  "Face for the pending new-article badge in `*nnus-summary*'."
  :group 'nnus-faces)

(defface nnus-article-header-name
  '((t :inherit bold))
  "Face for RFC 5322 header field names in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-header-value
  '((t :inherit default))
  "Face for RFC 5322 header field values in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-header-subject
  '((t :inherit bold))
  "Face for the Subject header value in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-header-from
  '((t :inherit (bold underline)))
  "Face for the From header value in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-header-crosspost
  '((t :inherit (bold warning)))
  "Face for crossposted comma-separated Newsgroups headers."
  :group 'nnus-faces)

(defface nnus-article-header-routing
  '((t :inherit nnus-ui-attention))
  "Face for reply and followup routing headers in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-header-date
  '((t :inherit nnus-ui-muted))
  "Face for Date and X-Sent header values in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-cite-attribution
  '((t :inherit (italic nnus-ui-info)))
  "Face for citation attribution lead-in lines in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-code-block
  '((t))
  "Subtle surface tint face for verbatim code blocks on GUI."
  :group 'nnus-faces)

(defface nnus-article-html-bar
  '((((type graphic)))
    (t :inherit header-line))
  "Surface face for the inline HTML renderer switcher toolbar."
  :group 'nnus-faces)

(defface nnus-article-banner-info
  '((((type graphic)))
    (t :inherit header-line))
  "Surface face for informational banners inside `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-banner-positive
  '((((type graphic)))
    (t :inherit header-line))
  "Surface face for positive verification boundaries in Article."
  :group 'nnus-faces)

(defface nnus-article-mid-button
  '((t :inherit (underline nnus-ui-info)))
  "Face for clickable Message-ID referral buttons in Article."
  :group 'nnus-faces)

(defface nnus-article-quote-1
  '((t :inherit font-lock-comment-face))
  "Face for first-level quoted passages in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-quote-2
  '((t :inherit font-lock-doc-face))
  "Face for second-level quoted passages in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-quote-3
  '((t :inherit (italic shadow)))
  "Face for deeply nested quoted passages in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-signature
  '((t :inherit shadow))
  "Face for trailing signature blocks in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-code
  '((t :inherit fixed-pitch))
  "Face for verbatim code blocks in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-notice
  '((t :inherit warning))
  "Face for diagnostic and status notices in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-attachment
  '((t :inherit (italic shadow)))
  "Face for attachment summary lines in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-mime-button
  '((t :inherit (bold underline)))
  "Face for clickable MIME part buttons in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-fold
  '((t :inherit (bold shadow)))
  "Face for collapsible quote and large-part toggle buttons."
  :group 'nnus-faces)

(defface nnus-article-url
  '((t :inherit link))
  "Face for clickable URL buttons in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-emphasis-bold
  '((t :inherit bold))
  "Face for emphasized `*bold*' text in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-emphasis-italic
  '((t :inherit italic))
  "Face for emphasized `/italic/' text in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-emphasis-underline
  '((t :inherit underline))
  "Face for emphasized `_underline_' text in `*nnus-article*'."
  :group 'nnus-faces)

(defface nnus-article-html-proportional
  '((t :inherit variable-pitch))
  "Face for HTML prose when proportional fonts are enabled."
  :group 'nnus-faces)

(provide 'nnus-faces)
;;; nnus-faces.el ends here
