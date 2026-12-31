;;; indent.el --- indent a file as batch Emacs does  -*- lexical-binding: t -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; Usage: emacs -Q --batch -l indent.el MODE INPUT OUTPUT
;; Visits INPUT in MODE, indents the whole buffer with `indent-region' and writes it to OUTPUT, with the
;; user's global defaults (indent-tabs-mode nil, tab-width 4); the user's configuration sets nothing else
;; for Lisp indentation. The libraries whose macros declare their indentation are loaded first, as in any
;; running Emacs and as tables.el loads them, so cl-flet and pcase indent as their declarations say.

(dolist (lib '(subr-x cl-lib cl-macs cl-generic cl-extra pcase seq map gv rx ert eieio eieio-core thunk
               generator let-alist use-package cl-indent scheme))
  (ignore-errors (require lib)))
(setq-default indent-tabs-mode nil
              tab-width 4)
(let* ((mode (intern (pop command-line-args-left)))
       (input (pop command-line-args-left))
       (output (pop command-line-args-left)))
  (with-temp-buffer
    (insert-file-contents input)
    (funcall mode)
    (indent-region (point-min) (point-max))
    (write-region nil nil output)))
