import json, sys, urllib.request
for name in sys.argv[1:]:
    req = urllib.request.Request("https://crates.io/api/v1/crates/" + name,
                                 headers={"User-Agent": "ned-research (local script)"})
    try:
        d = json.load(urllib.request.urlopen(req, timeout=20))
    except Exception as e:
        print(name, "ERROR", e); continue
    c = d.get("crate", {})
    vs = [v for v in d.get("versions", []) if not v.get("yanked")]
    stable = c.get("max_stable_version")
    v0 = next((v for v in vs if v["num"] == stable), vs[0] if vs else {})
    print("%-22s stable=%-12s newest=%-14s released=%s updated=%s license=%s msrv=%s dl=%s" % (
        c.get("name"), stable, c.get("newest_version"), (v0.get("created_at") or "")[:10],
        (c.get("updated_at") or "")[:10], v0.get("license"), v0.get("rust_version"), c.get("downloads")))
