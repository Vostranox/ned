;;; probe7.el --- word-wrap exact-fit cases -*- lexical-binding: t -*-
(load (expand-file-name "probe-lib.el" (getenv "PROBE_DIR")) nil t)
(probe-start
 "dump7.txt"
 (list
  (cons 0.5 (lambda ()
              (probe-clean-windows)
              (let ((buf (get-buffer-create "ww2")) (w (selected-window)) tw)
                (split-window-right 64)
                (set-window-buffer w buf) (select-window w) (set-buffer buf)
                (text-mode)
                (redisplay t)
                (setq tw (window-max-chars-per-line))
                (erase-buffer)
                (insert (make-string 52 ?a) " " "bbbb" " ccc dd\n")      ; word ends exactly at edge, then space
                (insert (make-string 52 ?a) " " "bbbb" "\n")            ; word ends exactly at edge then EOL
                (insert (make-string 52 ?a) " " "bbbbb" " ccc\n")       ; word overflows by 1
                (insert (make-string 50 ?a) " " "bbbb" "   ccc\n")      ; spaces overflow
                (insert "x" (make-string 55 ?\s) "y\n")                 ; long run of spaces
                (insert (make-string 56 ?a) "\t" "b\n")                 ; tab at last col in word wrap
                (goto-char (point-min))
                (redisplay t)
                (probe-log "TW=%d" tw)
                (let ((n 1))
                  (while (not (eobp))
                    (let* ((b (line-beginning-position)) (e (line-end-position))
                           (rows (probe-row-starts b (max e (1+ b)))))
                      (probe-log "WW L%d len=%d starts=%S" n (- e b) (mapcar (lambda (r) (- r b)) rows)))
                    (forward-line 1) (setq n (1+ n)))))))
  (cons 0.3 (lambda () (probe-shot "P7-ww")))))
