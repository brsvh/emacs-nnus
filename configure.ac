# Copyright (C) 2026 Bingshan Chang <chang@bingshan.org>
# Process this file with autoconf to produce a configure script.

AC_PREREQ([2.71])
AC_INIT([nnus], [0.4.0])
AC_CONFIG_AUX_DIR([build-aux])
AC_CONFIG_SRCDIR([src/daemon/src/main.rs])

AM_INIT_AUTOMAKE([1.16 foreign subdir-objects -Wall -Werror])

AC_PROG_INSTALL

# Native libraries
PKG_PROG_PKG_CONFIG
PKG_CHECK_MODULES([SQLITE3], [sqlite3 >= 3.37])
PKG_CHECK_MODULES([ZSTD], [libzstd >= 1.5])

# Rust toolchain
AC_ARG_VAR([CARGO], [Cargo package manager command])
AC_PATH_PROG([CARGO], [cargo], [no])
AS_IF([test "x$CARGO" = "xno"],
  [AC_MSG_ERROR([cargo is required to build nnus])])

AC_ARG_VAR([RUSTC], [Rust compiler command])
AC_PATH_PROG([RUSTC], [rustc], [no])
AS_IF([test "x$RUSTC" = "xno"],
  [AC_MSG_ERROR([rustc is required to build nnus])])

AC_ARG_ENABLE([debug],
  [AS_HELP_STRING([--enable-debug],
    [build Rust crates in debug profile instead of release])],
  [AS_CASE([$enableval],
    [yes|no], [enable_debug=$enableval],
    [AC_MSG_ERROR([--enable-debug expects yes or no])])],
  [enable_debug=no])

AS_IF([test "x$enable_debug" = "xyes"],
  [CARGO_PROFILE_FLAG=""
    CARGO_TARGET_SUBDIR="debug"],
  [CARGO_PROFILE_FLAG="--release"
    CARGO_TARGET_SUBDIR="release"])
AC_SUBST([CARGO_PROFILE_FLAG])
AC_SUBST([CARGO_TARGET_SUBDIR])

# GNU Emacs and Lisp installation directory
AM_PATH_LISPDIR
AS_IF([test "x$EMACS" = "xno" || test "x$EMACS" = "x"],
  [AC_MSG_ERROR([GNU Emacs >= 30.1 is required to build nnus])])

AC_MSG_CHECKING([for GNU Emacs >= 30.1])
AS_IF([
    "$EMACS" --batch -Q \
    --eval '(kill-emacs (if (version<= "30.1" emacs-version) 0 1))' \
    >/dev/null 2>&1
  ],
  [AC_MSG_RESULT([yes])],
  [AC_MSG_RESULT([no])
    AC_MSG_ERROR([GNU Emacs >= 30.1 is required])])

# Optional yibie/textui load-path directory
AC_ARG_WITH([textui],
  [AS_HELP_STRING([--with-textui=DIR],
    [directory containing yibie/textui Lisp sources])],
  [AS_CASE([$withval],
    [yes], [AC_MSG_ERROR([--with-textui requires a directory path])],
    [no|""], [TEXTUI_DIR=""],
    [TEXTUI_DIR=$withval])],
  [TEXTUI_DIR=""])

AS_IF([test "x$TEXTUI_DIR" != "x"],
  [EMACS_TEXTUI_FLAG="-L $TEXTUI_DIR"],
  [EMACS_TEXTUI_FLAG=""])
AC_SUBST([TEXTUI_DIR])
AC_SUBST([EMACS_TEXTUI_FLAG])

AC_MSG_CHECKING([for yibie/textui >= 0.9.0])
AS_IF([
    "$EMACS" --batch -Q $EMACS_TEXTUI_FLAG \
    --eval '(progn
    (require '\''textui)
    (require '\''lisp-mnt)
    (let* ((f (or (locate-library "textui.el")
    (locate-library "textui.el.gz")))
    (ver (and f (with-temp-buffer
    (insert-file-contents f)
    (or (lm-header "package-version")
    (lm-version))))))
    (kill-emacs (if (and ver (version<= "0.9.0" ver)) 0 1))))' \
    >/dev/null 2>&1
  ],
  [AC_MSG_RESULT([yes])],
  [AC_MSG_RESULT([no])
    AC_MSG_ERROR([yibie/textui >= 0.9.0 is required;
      pass --with-textui=DIR (and DISTCHECK_CONFIGURE_FLAGS="--with-textui=DIR"
      for distcheck)])])

AC_CONFIG_FILES([Makefile])
AC_OUTPUT
