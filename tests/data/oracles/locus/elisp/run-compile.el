;;; -*- lexical-binding: t -*-
(require 'compile)
(setq compilation-scroll-output t)
(setq default-directory (file-name-as-directory (getenv "RUNDIR")))
(dolist (cmd (list "printf 'main.c:3:5: error: boom\\nmain.c:4:1: warning: meh\\nmain.c:5:1: note: fyi\\n'; exit 2"
                   "echo ok"
                   "sleep 0.2; kill -TERM $$"))
  (let ((buf (compilation-start cmd)))
    (with-current-buffer buf
      (let ((proc (get-buffer-process buf)))
        (while (and proc (process-live-p proc)) (accept-process-output proc 0.05))
        (accept-process-output nil 0.2))
      (princ (format "=== %S\n--- buffer text:\n%s--- end\nmode-line-process => %S\nformatted => %S\nerrors=%d warnings=%d infos=%d\n"
                     cmd (buffer-substring-no-properties (point-min) (point-max))
                     mode-line-process (format-mode-line mode-line-process)
                     compilation-num-errors-found compilation-num-warnings-found compilation-num-infos-found))
      (kill-buffer buf))))
