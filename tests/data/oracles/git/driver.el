;;; driver.el --- Exercise magit in batch mode and log its git calls  -*- lexical-binding: t -*-

;; Usage: emacs --batch -Q --init-directory=EMACSD -l driver.el REPO
;; Every git invocation is logged by the wrapper in bin/git (via PATH).

(defvar research-root (file-name-directory load-file-name))
(defvar research-repo (expand-file-name (car command-line-args-left)))
(defvar research-log (getenv "GITLOG"))
(defvar research-phases (split-string (or (getenv "PHASES") "all") ","))

(setq user-emacs-directory (expand-file-name "emacsd/" research-root))
(setq server-name "magit-research")
(setq server-use-tcp t
      server-host "127.0.0.1"
      server-auth-dir (expand-file-name "sock/" research-root))
(setq exec-path (cons (expand-file-name "bin/" research-root) exec-path))
(setenv "PATH" (concat (expand-file-name "bin/" research-root) ":" (getenv "PATH")))
(setenv "GIT_EDITOR")                   ; unset, like a normal desktop session

(let ((elpa (expand-file-name "elpa/" user-emacs-directory)))
  (dolist (pkg '("compat-31.1.0.0" "cond-let-20261001.1537" "llama-20261001.1538"
                 "magit-section-20260926.1436" "transient-20261001.1359"
                 "with-editor-20261003.1832" "magit-20261005.508"
                 "diff-hl-20261001.135"))
    (add-to-list 'load-path (expand-file-name pkg elpa))))

(setq transient-save-history nil
      transient-history-file (expand-file-name "transient-history.el" user-emacs-directory)
      transient-values-file (expand-file-name "transient-values.el" user-emacs-directory)
      transient-levels-file (expand-file-name "transient-levels.el" user-emacs-directory))

;; The user's settings from lisp/adh-magit.el.
(setq magit-auto-revert-mode nil)
(setq magit-refresh-verbose t
      magit-commit-show-diff nil
      magit-revision-filter-files-on-follow t
      magit-log-margin '(t "%Y-%m-%d %H:%M" magit-log-margin-width t 18)
      magit-section-initial-visibility-alist
      '((staged . hide) (unstaged . hide) (untracked . hide)
        (stashes . hide) (unpushed . hide) (unpulled . hide)))
(require 'magit)
(put 'magit-log-mode 'magit-log-default-arguments '("-n1024"))
(setq magit-no-confirm t
      magit-save-repository-buffers 'dontask
      magit-delete-by-moving-to-trash nil)

(defun research-mark (fmt &rest args)
  (let ((line (concat "=== " (apply #'format fmt args) "\n")))
    (write-region line nil research-log t 'silent)
    (message "%s" (string-trim line))))

(defun research-wait (&optional timeout)
  "Wait until no git/emacsclient subprocess is running."
  (let ((deadline (+ (float-time) (or timeout 30))))
    (while (and (< (float-time) deadline)
                (seq-some (lambda (p)
                            (and (process-live-p p)
                                 (not (eq p server-process))
                                 (memq (process-type p) '(real pipe))
                                 (not (string-prefix-p "server" (process-name p)))))
                          (process-list)))
      (accept-process-output nil 0.05))
    (accept-process-output nil 0.2)))

(defmacro research-phase (name &rest body)
  (declare (indent 1))
  `(when (or (member "all" research-phases) (member ,name research-phases))
     (research-mark "PHASE %s" ,name)
     (let ((t0 (float-time)))
       (condition-case err
           (progn ,@body)
         (error (research-mark "ERROR in %s: %S" ,name err)))
       (research-wait)
       (research-mark "END %s (%.3fs)" ,name (- (float-time) t0)))))

(defun research-status-buffer ()
  (let ((default-directory research-repo))
    (magit-get-mode-buffer 'magit-status-mode)))

(defun research-goto (ident)
  "Go to section IDENT in the status buffer, expanding its ancestors first.
Ancestors are expanded top-down so that deferred bodies get inserted."
  (let ((n (length ident)) section)
    (dotimes (i n)
      (let ((s (magit-get-section (nthcdr (- n i 1) ident))))
        (unless s (error "No section %S" (nthcdr (- n i 1) ident)))
        (magit-section-show s)
        (setq section s)))
    (goto-char (oref section start))
    section))

(defun research-call (cmd &rest args)
  (let ((this-command cmd)
        (current-prefix-arg nil))
    (apply cmd args)))

(let ((default-directory research-repo))
  (research-phase "status-create"
    (magit-status-setup-buffer research-repo))

  (with-current-buffer (research-status-buffer)
    (research-phase "status-refresh"
      (magit-refresh))

    (research-phase "status-dump"
      (write-region (concat "--- status buffer text ---\n"
                            (buffer-substring-no-properties (point-min) (point-max))
                            "--- end ---\n")
                    nil research-log t 'silent))

    (research-phase "stage-hunk"
      (research-goto '((file . "a.txt") (unstaged) (status)))
      (magit-section-show (magit-current-section))
      (forward-line 1)                  ; first hunk heading
      (research-call #'magit-stage))

    (research-phase "unstage-hunk"
      (research-goto '((file . "a.txt") (staged) (status)))
      (forward-line 1)
      (research-call #'magit-unstage))

    (research-phase "stage-region"
      (research-goto '((file . "a.txt") (unstaged) (status)))
      (forward-line 1)
      ;; Select the "-line 3" line of the first hunk only.
      (re-search-forward "^-line 3$")
      (beginning-of-line)
      (push-mark (point) t t)
      (end-of-line)
      (transient-mark-mode 1)
      (setq mark-active t)
      (research-call #'magit-stage)
      (deactivate-mark))

    (research-phase "stage-file"
      (research-goto '((file . "a.txt") (unstaged) (status)))
      (research-call #'magit-stage))

    (research-phase "unstage-file"
      (research-goto '((file . "a.txt") (staged) (status)))
      (research-call #'magit-unstage))

    (research-phase "discard-hunk"
      (research-goto '((file . "b.py") (unstaged) (status)))
      (forward-line 1)
      (research-call #'magit-discard))

    (research-phase "stage-untracked-file"
      (research-goto '((file . "new.txt") (untracked) (status)))
      (research-call #'magit-stage))

    (research-phase "stage-all-modified"
      (research-call #'magit-stage-modified))

    (research-phase "unstage-all"
      (research-call #'magit-unstage-all))

    (research-phase "commit"
      (research-call #'magit-stage-modified)
      (research-wait)
      (let ((with-editor-emacsclient-executable with-editor-emacsclient-executable))
        (research-mark "emacsclient=%s" with-editor-emacsclient-executable)
        (research-call #'magit-commit-create '("--verbose")))
      (let ((deadline (+ (float-time) 20)) buf)
        (while (and (not (setq buf (seq-find (lambda (b)
                                                (string-suffix-p "COMMIT_EDITMSG"
                                                                 (or (buffer-file-name b) "")))
                                              (buffer-list))))
                    (< (float-time) deadline))
          (accept-process-output nil 0.05))
        (if (not buf)
            (research-mark "no COMMIT_EDITMSG buffer appeared")
          (with-current-buffer buf
            (write-region (concat "--- COMMIT_EDITMSG ---\n" (buffer-string) "--- end ---\n")
                          nil research-log t 'silent)
            (goto-char (point-min))
            (insert "Research commit\n\nBody text.")
            (with-editor-finish nil)))))

    (research-phase "log-current"
      (magit-log-current (car (magit-log-arguments)) nil))

    (research-phase "show-commit"
      (magit-show-commit "HEAD" '("--stat" "--no-ext-diff") nil))

    (research-phase "diff-range"
      (magit-diff-range "HEAD~1..HEAD" '("--stat" "--no-ext-diff")))

    (research-phase "diff-unstaged"
      (magit-diff-unstaged '("--stat" "--no-ext-diff")))

    (research-phase "reflog"
      (magit-reflog-current))

    (research-phase "show-refs"
      (magit-show-refs-head))

    (research-phase "stash-list"
      (magit-stash-list))

    (research-phase "stash-show"
      (magit-stash-show "stash@{0}" '("--no-ext-diff") nil))))

(let ((default-directory research-repo))
  (research-phase "file-log-follow"
    (with-current-buffer (find-file-noselect (expand-file-name "a.txt" research-repo))
      (let ((magit-direct-use-buffer-arguments 'never))
        (magit-log-buffer-file t))))

  (research-phase "line-log"
    (with-current-buffer (find-file-noselect (expand-file-name "a.txt" research-repo))
      (let ((magit-log-buffer-file-locked nil))
        (magit-log-buffer-file nil 3 5))))

  (research-phase "blame"
    (with-current-buffer (find-file-noselect (expand-file-name "a.txt" research-repo))
      (magit-blame-addition (magit-blame-arguments))
      (research-wait)
      (research-mark "blame overlays=%d"
                     (length (seq-filter (lambda (o) (overlay-get o 'magit-blame-chunk))
                                         (overlays-in (point-min) (point-max)))))
      (magit-blame-quit)))

  (research-phase "stash-both"
    (with-current-buffer (research-status-buffer)
      (write-region "stash change\n" nil (expand-file-name "README.md" research-repo) t)
      (magit-stash-both "Research stash" nil)))

  (research-phase "stash-pop"
    (with-current-buffer (research-status-buffer)
      (magit-stash-pop "stash@{0}")))

  (research-phase "branch-and-checkout"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-branch-and-checkout "topic" "main" nil)))

  (research-phase "checkout"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-checkout "main" nil)))

  (research-phase "fetch-upstream"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-fetch-from-upstream "origin" '("--prune"))))

  (research-phase "pull-rebase"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-run-git "stash" "push" "--include-untracked" "-m" "pre-pull")
      (research-call #'magit-pull-from-upstream '("--rebase=true"))))

  (research-phase "push-upstream"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-push-current-to-upstream '("--force-with-lease"))))

  (research-phase "push-pushremote"
    (with-current-buffer (research-status-buffer)
      (magit-set "origin" "remote.pushDefault")
      (research-call #'magit-push-current-to-pushremote '("--follow-tags"))))

  (research-phase "tag-create"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-tag-create "v1.1" "HEAD" nil)))

  (research-phase "merge-ff-only"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-merge-plain "feature/x" '("--no-ff"))))

  (research-phase "reset-hard"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-reset-hard "HEAD~1")))

  (research-phase "cherry-pick"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-cherry-copy '("origin/feature/x") '("--ff"))))

  (research-phase "revert-no-commit"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-revert-no-commit "HEAD" '("--edit"))
      (research-wait)
      (magit-run-git "reset" "--hard" "HEAD")))

  (research-phase "rebase-interactive"
    (with-current-buffer (research-status-buffer)
      (research-call #'magit-rebase-interactive-1
                     (if (magit-rev-verify "HEAD~2") "HEAD~2" "HEAD~1")
                     '("--autostash") "msg" nil nil t nil t))
    (let ((deadline (+ (float-time) 20)) buf)
      (while (and (not (setq buf (seq-find (lambda (b)
                                              (string-suffix-p "git-rebase-todo"
                                                               (or (buffer-file-name b) "")))
                                            (buffer-list))))
                  (< (float-time) deadline))
        (accept-process-output nil 0.05))
      (if (not buf)
          (research-mark "no git-rebase-todo buffer appeared")
        (with-current-buffer buf
          (write-region (concat "--- git-rebase-todo ---\n" (buffer-string) "--- end ---\n")
                        nil research-log t 'silent)
          (with-editor-finish nil)))))

  (research-phase "worktree-add"
    (with-current-buffer (research-status-buffer)
      (cl-letf (((symbol-function 'magit-diff-visit-directory) #'ignore))
        (research-call #'magit-worktree-checkout
                       (expand-file-name "../demo_wt" research-repo) "feature/x"))))

  (research-phase "status-after"
    (with-current-buffer (research-status-buffer)
      (magit-refresh)
      (write-region (concat "--- status buffer text ---\n"
                            (buffer-substring-no-properties (point-min) (point-max))
                            "--- end ---\n")
                    nil research-log t 'silent))))

(unless (bound-and-true-p research-no-exit)
  (research-mark "DONE")
  (kill-emacs 0))
