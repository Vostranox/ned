;;; -*- lexical-binding: t -*-
(require 'compile)
(load (expand-file-name "elpa/rust-mode-20260725.1442/rust-compile.el" user-emacs-directory) nil t)
(princ (format "ORDER: %S\n" (seq-take compilation-error-regexp-alist 9)))
(load (expand-file-name "elisp/parse-docs.el" (getenv "S")) nil t)
