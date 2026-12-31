;;; menus.el --- Render magit transient menus as text in batch mode  -*- lexical-binding: t -*-

(defvar research-root (file-name-directory load-file-name))
(defvar research-repo (expand-file-name (car command-line-args-left)))
(defvar research-out (expand-file-name "logs/menus.txt" research-root))

(setq user-emacs-directory (expand-file-name "emacsd/" research-root))
(setq exec-path (cons (expand-file-name "bin/" research-root) exec-path))
(setenv "GIT_EDITOR")
(let ((elpa (expand-file-name "elpa/" user-emacs-directory)))
  (dolist (pkg '("compat-31.1.0.0" "cond-let-20261001.1537" "llama-20261001.1538"
                 "magit-section-20260926.1436" "transient-20261001.1359"
                 "with-editor-20261003.1832" "magit-20261005.508"))
    (add-to-list 'load-path (expand-file-name pkg elpa))))
(setq transient-save-history nil
      transient-history-file (expand-file-name "transient-history.el" user-emacs-directory)
      transient-values-file (expand-file-name "transient-values.el" user-emacs-directory)
      transient-levels-file (expand-file-name "transient-levels.el" user-emacs-directory))
(setq magit-auto-revert-mode nil)
(require 'magit)
(load "magit-autoloads" nil t)
(dolist (f '(magit-gitignore magit-subtree magit-notes magit-sparse-checkout magit-clone magit-dired magit-bookmark git-rebase)) (require f))
(put 'magit-log-mode 'magit-log-default-arguments '("-n1024"))
(require 'magit-files)
(require 'magit-submodule)
(require 'magit-blame)
(require 'magit-ediff)
(require 'magit-patch)
(require 'magit-bisect)
(require 'magit-extras)
(require 'git-commit)

;; The user's menu modifications from lisp/adh-magit.el.
(defun adh-magit-log-trace-region-or-line () (interactive))
(defun adh-magit-log-buffer-file-follow () (interactive))
(defun adh-toggle-magit-blame () (interactive))
(defun adh-magit-restore-current () (interactive))
(defun adh-magit-submodule-update-all () (interactive))
(defun adh-magit-submodule-foreach () (interactive))
(transient-replace-suffix 'magit-file-dispatch 'magit-log-trace-definition
  '("t" "Trace" adh-magit-log-trace-region-or-line))
(transient-replace-suffix 'magit-file-dispatch 'magit-log-buffer-file
  '("l" "Log" adh-magit-log-buffer-file-follow :if-not-derived dired-mode))
(transient-replace-suffix 'magit-file-dispatch 'magit-blame-addition
  '("b" "Blame" adh-toggle-magit-blame))
(transient-append-suffix 'magit-file-dispatch ", c"
  '(", R" "Restore" adh-magit-restore-current))
(transient-append-suffix 'magit-submodule 'magit-fetch-modules
  '("U" "Update all modules" adh-magit-submodule-update-all))
(transient-append-suffix 'magit-submodule 'adh-magit-submodule-update-all
  '("!" "Run in each module" adh-magit-submodule-foreach))

(defun research-render (prefix &optional setup)
  (condition-case err
      (progn
        (funcall (or setup (lambda () (transient-setup prefix))))
        (let ((buf (get-buffer " *transient*")))
          (write-region
           (format "\n######## %s ########\n%s\n" prefix
                   (if buf
                       (with-current-buffer buf
                         (buffer-substring-no-properties (point-min) (point-max)))
                     "(no menu buffer)"))
           nil research-out t 'silent))
        (transient-quit-all))
    (error (write-region (format "\n######## %s ERROR %S\n" prefix err)
                         nil research-out t 'silent)
           (ignore-errors (transient-quit-all)))))

(write-region "" nil research-out nil 'silent)
(let ((default-directory research-repo))
  (magit-status-setup-buffer research-repo)
  (with-current-buffer (magit-get-mode-buffer 'magit-status-mode)
    (dolist (p (if (getenv "MENUS") (mapcar #'intern (split-string (getenv "MENUS") ","))
                 '(magit-dispatch magit-log)))
      (research-render p (lambda ()
                           (if (memq p '(magit-show-refs))
                               (transient-setup p)
                             (call-interactively p)))))
    (research-render 'magit-file-dispatch
                     (lambda ()
                       (with-current-buffer (find-file-noselect
                                             (expand-file-name "a.txt" research-repo))
                         (call-interactively #'magit-file-dispatch))))
    (research-render 'git-commit-insert-trailer
                     (lambda () (transient-setup 'git-commit-insert-trailer)))))
(kill-emacs 0)
