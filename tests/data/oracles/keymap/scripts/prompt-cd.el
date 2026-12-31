;;; prompt-cd.el --- C-d in a prompt  -*- lexical-binding: t; -*-
;; The C-d bindings of the prompt maps, then key replays through the real command loop: <f19> prints the
;; prompt depth and the selected window (`first' is the frame's first window) without leaving the prompt.
(defun pcd-name (window)
  (cond ((window-minibuffer-p window) "minibuffer")
        ((eq window (frame-first-window)) "first")
        (t (format "other:%s" (buffer-name (window-buffer window))))))
(defun pcd-probe ()
  "Print the prompt depth and the selected window."
  (interactive)
  (princ (format "   depth=%d selected=%s\n" (minibuffer-depth) (pcd-name (selected-window)))))
(keymap-global-set "<f19>" #'pcd-probe)
(require 'vertico)
(dolist (map '(minibuffer-local-map vertico-map))
  (princ (format "lookup\t%s\tC-d\t%S\n" map (keymap-lookup (symbol-value map) "C-d"))))
(defun pcd-run (label setup keys)
  (princ (format "--- %s [%s]\n" label keys))
  (delete-other-windows)
  (switch-to-buffer (get-buffer-create "a"))
  (funcall setup)
  (princ (format "   start selected=%s windows=%d\n" (pcd-name (selected-window)) (length (window-list))))
  (condition-case err
      (execute-kbd-macro (kbd keys))
    (quit (princ "   quit"))
    (error (princ (format "   error %S" err))))
  ;; The command loop prints "Quit" without a newline when C-g leaves the prompt.
  (terpri))
(pcd-run "one window" #'ignore "M-x <f19> C-d <f19> C-d <f19> C-g")
(pcd-run "two windows, M-x from the second"
         (lambda () (split-window-right) (other-window 1) (switch-to-buffer (get-buffer-create "b")))
         "M-x <f19> C-d <f19> C-d <f19> C-d <f19> C-g")
