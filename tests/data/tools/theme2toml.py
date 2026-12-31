"""Convert a JSON dump of Emacs faces into ned theme TOML (format 1).
Face names keep Emacs spelling minus a trailing "-face"; colours stay palette keys."""
import json, sys

def q(s):
    return json.dumps(s, ensure_ascii=False)  # TOML basic strings accept JSON string escapes used here

def val(v):
    if isinstance(v, bool):
        return "true" if v else "false"
    if isinstance(v, (int, float)):
        return repr(v)
    if isinstance(v, str):
        return q(v)
    if isinstance(v, list):
        return "[" + ", ".join(val(x) for x in v) + "]"
    if isinstance(v, dict):
        items = [(k, x) for k, x in v.items() if x is not None]
        return "{ " + ", ".join("%s = %s" % (k, val(x)) for k, x in items) + " }"
    raise TypeError(v)

RENAME = {"foreground": "fg", "background": "bg", "strike_through": "strike"}

def main(src, dst):
    d = json.load(open(src))
    out = []
    out.append("# ned theme, format 1. Generated from %s" % src.split("/")[-1])
    out.append("[theme]")
    out.append("name = %s" % q(d["name"]))
    out.append('kind = "dark"')
    out.append("format = 1")
    out.append("")
    out.append("[palette]")
    for k, v in d["palette"].items():
        out.append("%s = %s" % (q(k), q(v)))
    out.append("")
    out.append("[derived]")
    for k, v in d["derived"].items():
        out.append("%s = { mix = %s }   # %s" % (q(k), val(v["mix"]), v["hex"]))
    out.append("")
    out.append("[faces]")
    n = 0
    for f in d["faces"]:
        name = f["face"]
        if name.endswith("-face"):
            name = name[:-5]
        attrs = {}
        for k, v in f.items():
            if k == "face":
                continue
            k2 = RENAME.get(k, k)
            if k2 == "box" and isinstance(v, dict):
                v = {"width": v.get("line_width"), "color": v.get("color"), "style": v.get("style")}
            if k2 == "inherit" and isinstance(v, str):
                v = v[:-5] if v.endswith("-face") else v
            attrs[k2] = v
        out.append("%s = %s" % (q(name), val(attrs) if attrs else "{}"))
        n += 1
    open(dst, "w").write("\n".join(out) + "\n")
    print("faces:", n, "bytes:", len("\n".join(out)))

main(sys.argv[1], sys.argv[2])
