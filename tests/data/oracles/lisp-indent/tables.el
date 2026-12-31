;;; tables.el --- the Lisp indent methods of batch Emacs as Lua data  -*- lexical-binding: t -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; Usage: emacs -Q --batch -l tables.el STYLE   (STYLE: elisp, common-lisp or scheme)
;; Prints the `forms' of runtime/languages/<pack>/indent.lua: every symbol's `lisp-indent-function'
;; (Emacs Lisp), `common-lisp-indent-function' with the `lisp-indent-function' fallback cl-indent reads
;; (Common Lisp), or `scheme-indent-function' (Scheme), after loading the libraries below.

(require 'cl-lib)
(dolist (lib '(subr-x cl-lib cl-macs cl-generic cl-extra pcase seq map gv rx ert eieio eieio-core thunk
               generator let-alist use-package cl-indent scheme))
  (ignore-errors (require lib)))
(defun ned--lua-key (name) (format "[%S]" name))
(defun ned--lua-value (v)
  (cond ((integerp v) (number-to-string v))
        ((null v) "\"nil\"")
        ((symbolp v) (format "%S" (symbol-name v)))
        ((consp v) (concat "{ " (mapconcat #'ned--lua-value v ", ") " }"))
        (t (error "bad %S" v))))
(defun ned--dump (style prop &optional fallback)
  (let (rows)
    (mapatoms
     (lambda (sym)
       (let ((v (or (get sym prop)
                    (and fallback (not (get sym prop)) (get sym 'lisp-indent-function)))))
         (when (and v (or (integerp v) (symbolp v) (consp v)))
           (push (cons (symbol-name sym) v) rows)))))
    (setq rows (sort rows (lambda (a b) (string< (car a) (car b)))))
    (princ (format "-- %s: %d forms\n" style (length rows)))
    (dolist (r rows)
      (princ (format "    %s = %s,\n" (ned--lua-key (car r)) (ned--lua-value (cdr r)))))))
(defun ned--dump-elisp ()
  (let (rows)
    (mapatoms
     (lambda (sym)
       (when (fboundp sym)
         (let ((v (ignore-errors (function-get sym 'lisp-indent-function))))
           (when (or (integerp v) (eq v 'defun))
             (push (cons (symbol-name sym) v) rows))))))
    (setq rows (sort rows (lambda (a b) (string< (car a) (car b)))))
    (princ (format "-- elisp: %d forms\n" (length rows)))
    (dolist (r rows)
      (princ (format "    %s = %s,\n" (ned--lua-key (car r)) (ned--lua-value (cdr r)))))))
(pcase (car command-line-args-left)
  ("elisp" (ned--dump-elisp))
  ("common-lisp" (ned--dump "common-lisp" 'common-lisp-indent-function t))
  ("scheme" (ned--dump "scheme" 'scheme-indent-function)))
(setq command-line-args-left nil)
