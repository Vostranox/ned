;;; remap.el --- the major mode the GLSL file names select  -*- lexical-binding: t; -*-
;; One `auto' line per file name of ned's glsl.toml: the mode `set-auto-mode' selects. Then the remap
;; entries of glsl-mode and glsl-ts-mode, and the mode `M-x glsl-mode' gives (a mode called directly is
;; not remapped). The example profile (examples/adh-custom-post-init.el) defines adh-glsl-mode.
(defvar remap-names
  '("x.glsl" "x.vert" "x.frag" "x.geom" "x.tesc" "x.tese" "x.comp" "x.mesh" "x.task" "x.rgen" "x.rint"
    "x.rchit" "x.rahit" "x.rcall" "x.rmiss"))
(defvar remap-profile (if (fboundp 'adh-glsl-mode) "example" "default"))
(dolist (name remap-names)
  (with-temp-buffer
    (setq buffer-file-name (expand-file-name name default-directory))
    (condition-case err
        (set-auto-mode)
      (error (princ (format "%s\terror\t%s\t%S\n" remap-profile name err))))
    (princ (format "%s\tauto\t%s\t%s\n" remap-profile name major-mode))
    (set-buffer-modified-p nil)
    (setq buffer-file-name nil)))
(dolist (mode '(glsl-mode glsl-ts-mode))
  (princ (format "%s\tremap\t%s\t%S\n" remap-profile mode (alist-get mode major-mode-remap-alist))))
(with-temp-buffer
  (condition-case err
      (call-interactively #'glsl-mode)
    (error (princ (format "%s\terror\tM-x glsl-mode\t%S\n" remap-profile err))))
  (princ (format "%s\tcommand\tglsl-mode\t%s\n" remap-profile major-mode)))
