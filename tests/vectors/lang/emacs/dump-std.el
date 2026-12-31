;;; -*- lexical-binding: t -*-
(load (expand-file-name "elisp/dump-modes.el" default-directory) nil t)
(with-temp-buffer
  (fundamental-mode)
  (princ (json-encode `((file . "<standard-syntax-table>") (syntax . ,(ll-table (standard-syntax-table))))))
  (terpri))
