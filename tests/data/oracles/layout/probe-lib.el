;;; probe-lib.el --- helpers for display-layout golden probes -*- lexical-binding: t -*-

(require 'seq)
(require 'subr-x)

(defvar probe-dir (file-name-as-directory (getenv "PROBE_DIR")))
(defvar probe-out nil)
(defvar probe-steps nil)

(defun probe-log (fmt &rest args)
  (with-temp-buffer
    (insert (apply #'format fmt args) "\n")
    (write-region (point-min) (point-max) probe-out t 'silent)))

(defun probe-shot (name)
  (redisplay t)
  (let ((file (expand-file-name (concat "shots/" name ".png") probe-dir)))
    (call-process "grim" nil nil nil "-o" "HEADLESS-1" file)
    (probe-log "SHOT %s" file)))

(defun probe-run ()
  (if (null probe-steps)
      (progn (probe-log "DONE") (kill-emacs 0))
    (let ((step (pop probe-steps)))
      (run-with-timer
       (car step) nil
       (lambda ()
         (set-buffer (window-buffer (selected-window)))
         (condition-case err
             (funcall (cdr step))
           (error (probe-log "STEP ERROR %S" err)))
         (probe-run))))))

(defun probe-clean-windows ()
  "Delete side windows and make the largest window selected."
  (dolist (w (window-list nil 'nomini))
    (when (and (window-live-p w) (window-parameter w 'window-side))
      (ignore-errors (delete-window w))))
  (select-window (get-largest-window))
  (ignore-errors (delete-other-windows)))

(defun probe-start (out steps)
  (setq probe-out (expand-file-name out probe-dir))
  (when (file-exists-p probe-out) (delete-file probe-out))
  (setq probe-steps steps)
  (add-hook 'emacs-startup-hook (lambda () (run-with-timer 2.0 nil (lambda () (probe-clean-windows) (probe-run))))))

(defun probe-row-starts (beg end)
  "Return the list of screen-row start positions for the text from BEG to END
in the selected window, using `vertical-motion'."
  (save-excursion
    (goto-char beg)
    (let (rows (guard 0))
      (while (and (< (point) end) (< guard 1000))
        (push (point) rows)
        (setq guard (1+ guard))
        (let ((p (point)))
          (vertical-motion 1)
          (when (= p (point)) (goto-char end))))
      (nreverse rows))))

(defun probe-posn (pos)
  "Return (X . Y) pixel position of POS in the selected window, or nil."
  (let ((p (posn-at-point pos)))
    (and p (posn-x-y p))))

(defun probe-window-facts (tag)
  (probe-log "WINDOW %s body-width=%d body-height=%d text-width=%d max-chars=%d lnum-width=%S lnum-px=%S fringes=%S margins=%S start=%d end=%d hscroll=%d truncated-partial=%S total-width=%d"
             tag (window-body-width) (window-body-height) (window-text-width)
             (window-max-chars-per-line) (line-number-display-width)
             (line-number-display-width t) (window-fringes) (window-margins)
             (window-start) (window-end nil t) (window-hscroll)
             (truncated-partial-width-window-p) (window-total-width)))

(defun probe-line-info (tag lbeg lend)
  "Log screen rows of the line LBEG..LEND and x/y of every char."
  (let ((rows (probe-row-starts lbeg (max lend (1+ lbeg)))))
    (probe-log "LINE %s beg=%d end=%d len=%d rows=%d starts=%S cols=%S"
               tag lbeg lend (- lend lbeg) (length rows)
               (mapcar (lambda (r) (- r lbeg)) rows)
               (mapcar (lambda (r) (save-excursion (goto-char r) (current-column))) rows))
    (let (xs)
      (dotimes (i (1+ (- lend lbeg)))
        (let ((xy (probe-posn (+ lbeg i))))
          (push (if xy (format "%d:%d/%d" i (car xy) (cdr xy)) (format "%d:nil" i)) xs)))
      (probe-log "  XY %s" (string-join (nreverse xs) " ")))))

(provide 'probe-lib)
