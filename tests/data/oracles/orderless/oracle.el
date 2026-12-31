;;; oracle.el --- run the user's orderless config over candidate files (read-only)  -*- lexical-binding: t -*-
(setq native-comp-jit-compilation nil native-comp-enable-subr-trampolines nil)
(dolist (d (directory-files (expand-file-name "elpa/" user-emacs-directory) t "\\`[a-z]"))
  (when (file-directory-p d) (add-to-list 'load-path d)))
(require 'compat) (require 'orderless) (require 'consult)
(defun adh--orderless-dollar-tofu-dispatcher (pattern _index _total)
  "Copied verbatim from ~/.emacs.d/lisp/adh-minibuffer.el."
  (when (string-match-p "\\`[^!&].*\\$\\'" pattern)
    `(orderless-regexp . ,(concat (substring pattern 0 -1) consult--tofu-regexp "*$"))))
(setq completion-ignore-case t
      completion-styles '(orderless basic))
(add-to-list 'orderless-style-dispatchers #'adh--orderless-dollar-tofu-dispatcher)

(defvar ned-oracle-dir (file-name-directory load-file-name))

(defun ned-oracle-lines (name)
  "The non-empty lines of the file NAME next to this one."
  (with-temp-buffer
    (insert-file-contents (expand-file-name name ned-oracle-dir))
    (split-string (buffer-string) "\n" t)))

(defun ned-oracle-filter (query cands)
  "Orderless over CANDS for QUERY, in a `minibuffer-mode' buffer: the syntax table
\(`$' and `%' are word constituents) and the case table the user types with."
  (with-temp-buffer
    (minibuffer-mode)
    (condition-case err (orderless-filter query cands)
      (error (list (format "ERROR %S" err))))))

(defun ned-oracle-suite (cands-file queries-file out-file)
  "Write `QUERY\\tCOUNT\\tIDS' to OUT-FILE for every query of QUERIES-FILE over CANDS-FILE."
  (let ((cands (ned-oracle-lines cands-file))
        (queries (ned-oracle-lines queries-file))
        (idx (make-hash-table :test #'eq))
        (lines nil))
    (cl-loop for c in cands for i from 0 do (puthash c i idx))
    (dolist (q queries)
      (let ((ids (sort (delq nil (mapcar (lambda (s) (gethash s idx)) (ned-oracle-filter q cands)))
                       #'<)))
        (push (format "%s\t%d\t%s\n" q (length ids) (mapconcat #'number-to-string ids ",")) lines)))
    (with-temp-file (expand-file-name out-file ned-oracle-dir)
      (apply #'insert (nreverse lines)))))

(ned-oracle-suite "cands.txt" "queries.txt" "emacs.out")
(ned-oracle-suite "case-cands.txt" "case-queries.txt" "case.out")

;; Emacs' standard case table: `CHAR DOWNCASE UPCASE CANON' (hex) for every character up to
;; U+1FFFF that it changes.
(let ((canon (char-table-extra-slot (standard-case-table) 1)) (lines nil))
  (dotimes (c #x20000)
    (let ((d (downcase c)) (u (upcase c)) (k (or (and canon (aref canon c)) c)))
      (unless (and (eq d c) (eq u c) (eq k c))
        (push (format "%X %X %X %X\n" c d u k) lines))))
  (with-temp-file (expand-file-name "case-table.txt" ned-oracle-dir)
    (apply #'insert (nreverse lines))))

;; The minibuffer's non-word characters from U+0080 on, as ranges `FROM TO' (hex).
(with-temp-buffer
  (minibuffer-mode)
  (let ((start nil) (ranges nil))
    (dotimes (c #x110000)
      (let ((word (or (< c #x80) (eq (char-syntax c) ?w))))
        (cond ((and (not word) (not start)) (setq start c))
              ((and word start) (push (format "%X %X\n" start (1- c)) ranges) (setq start nil)))))
    (when start (push (format "%X 10FFFF\n" start) ranges))
    (let ((lines (nreverse ranges)))
      (with-temp-file (expand-file-name "nonword.txt" ned-oracle-dir)
        (apply #'insert lines)))))

;; Timing reference: orderless over the 620k paths, when they are present.
(let ((file (expand-file-name "../data/paths620k.txt" ned-oracle-dir)))
  (when (file-exists-p file)
    (let ((paths (with-temp-buffer (insert-file-contents file) (split-string (buffer-string) "\n" t))))
      (dolist (q '("lib py" "share icons png" "!test lib" "a.b" ",usi" "~shicpng"))
        (garbage-collect)
        (let* ((t0 (float-time)) (n (length (with-temp-buffer (minibuffer-mode) (orderless-filter q paths)))))
          (princ (format "emacs orderless-filter %-18S over %d paths: %d matches in %.0f ms\n"
                         q (length paths) n (* 1000 (- (float-time) t0)))))))))
