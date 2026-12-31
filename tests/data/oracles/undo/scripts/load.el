;;; load.el --- load the sandboxed configuration in batch  -*- lexical-binding: t; -*-
;; SPDX-License-Identifier: GPL-3.0-or-later
;; Copyright (C) 2026 Vostranox
;;
;; SANDBOX names a copy of ~/.emacs.d at the pinned revision (see ../PROVENANCE.toml); the real
;; configuration is never loaded or written.
(setq native-comp-jit-compilation nil
      native-comp-deferred-compilation nil)
;; meow sets the cursor shape of a text terminal with escape sequences; batch output must stay clean.
(advice-add 'send-string-to-terminal :override #'ignore)
(setq user-emacs-directory (file-name-as-directory (getenv "SANDBOX")))
(setq package-user-dir (expand-file-name "elpa" user-emacs-directory))
(load (expand-file-name "early-init.el" user-emacs-directory) nil t)
(load (expand-file-name "init.el" user-emacs-directory) nil t)
(run-hooks 'after-init-hook)
(message "INIT-ERRORS: %S count=%S" adh--init-errors-p adh--init-error-count)
(message "FEATURES: meow=%S adh-keybinds=%S" (featurep 'meow) (featurep 'adh-keybinds))
