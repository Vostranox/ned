;;; probe6.el --- row heights with overlay faces -*- lexical-binding: t -*-
(load (expand-file-name "probe-lib.el" (getenv "PROBE_DIR")) nil t)
(defun p6-ov (line h)
  (save-excursion
    (goto-char (point-min)) (forward-line (1- line))
    (let ((ov (make-overlay (line-beginning-position) (line-end-position))))
      (overlay-put ov 'face `(:height ,h)))))
(probe-start
 "dump6.txt"
 (list
  (cons 0.5 (lambda ()
              (let ((buf (get-buffer-create "heights3")))
                (with-current-buffer buf
                  (erase-buffer) (prog-mode)
                  (insert "normal line\nheading 1.1\nheading 1.2\nannotation 0.9\ndot 0.8\nheading 1.5\ncjk 日本語\nemoji 👍\nafter\n")
                  (p6-ov 2 1.1) (p6-ov 3 1.2) (p6-ov 4 0.9) (p6-ov 5 0.8) (p6-ov 6 1.5))
                (probe-clean-windows)
                (set-window-buffer (selected-window) buf)
                (set-buffer buf)
                (goto-char (point-min))
                (redisplay t)
                (let ((n 1))
                  (while (not (eobp))
                    (probe-log "HEIGHT L%d line-pixel-height=%d posn=%S eol-x=%S" n (line-pixel-height) (probe-posn (point))
                               (car (probe-posn (line-end-position))))
                    (forward-line 1) (setq n (1+ n)))))))
  (cons 0.3 (lambda () (probe-shot "P6-heights")))))
