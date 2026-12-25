;;; Directory Local Variables            -*- no-byte-compile: t -*-
;;; For more information see (info "(emacs) Directory Variables")

((nil . ((fill-column . 70)
         (sentence-end-double-space . t)))
 (autoconf-mode . ((fill-column . 80)
                   (indent-tabs-mode . nil)))
 (emacs-lisp-mode
  .
  ((indent-tabs-mode . nil)
   (eval
    .
    (let* ((root (locate-dominating-file
                  default-directory ".dir-locals.el"))
           (source (expand-file-name "lisp/" root)))
      (dolist (variable '(load-path
                          elisp-flymake-byte-compile-load-path))
        (make-local-variable variable)
        (add-to-list variable source))))))
 (makefile-mode . ((indent-tabs-mode . t)))
 (makefile-automake-mode . ((indent-tabs-mode . t)))
 (rust-mode . ((fill-column . 70)
               (indent-tabs-mode . nil)))
 (rust-ts-mode . ((fill-column . 70)
                  (indent-tabs-mode . nil)))
 (sh-mode . ((fill-column . 80)
             (indent-tabs-mode . nil)
             (sh-basic-offset . 2)))
 (bash-ts-mode . ((fill-column . 80)
                  (indent-tabs-mode . nil)
                  (sh-basic-offset . 2)))
 (texinfo-mode . ((fill-column . 72)
                  (indent-tabs-mode . nil))))
