;;; load.el --- load the sandboxed config in batch  -*- lexical-binding: t; -*-
(setq native-comp-jit-compilation nil
      native-comp-deferred-compilation nil)
(setq user-emacs-directory (file-name-as-directory (getenv "SANDBOX")))
(setq package-user-dir (expand-file-name "elpa" user-emacs-directory))
(setq inhibit-message nil)
(load (expand-file-name "early-init.el" user-emacs-directory) nil t)
(load (expand-file-name "init.el" user-emacs-directory) nil t)
(run-hooks 'after-init-hook)
(message "INIT-ERRORS: %S count=%S" adh--init-errors-p adh--init-error-count)
(message "FEATURES: meow=%S adh-keybinds=%S adh-meow=%S" (featurep 'meow) (featurep 'adh-keybinds) (featurep 'adh-meow))
