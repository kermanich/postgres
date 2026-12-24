"""What an S3 server allows a login for backups. Only the standard library.

s3.py rights : makes the bucket, its versions and rules, then tries everything that the login must not do.
s3.py wipe   : removes all objects under pg/ with that login, as a thief would.
Settings: S3_URL, S3_CA, ROOT_ACCESS_KEY, ROOT_SECRET_KEY, PG_KEY, PG_SECRET, READ_KEY, READ_SECRET, BUCKET.
"""
import base64, datetime, hashlib, hmac, json, os, ssl, sys, urllib.error, urllib.parse, urllib.request
import xml.etree.ElementTree as ET

URL, BUCKET, REGION = os.environ["S3_URL"], os.environ["BUCKET"], "us-east-1"
ROOT = (os.environ["ROOT_ACCESS_KEY"], os.environ["ROOT_SECRET_KEY"])
PG = (os.environ["PG_KEY"], os.environ["PG_SECRET"])
READ = (os.environ["READ_KEY"], os.environ["READ_SECRET"])
TLS = ssl.create_default_context(cafile=os.environ["S3_CA"])
bad = 0


def call(who, method, key="", query=None, body=b""):
    """Status, headers and body. An answer that is no answer raises."""
    path = "/" + BUCKET + ("/" + urllib.parse.quote(key) if key else "")
    enc = lambda s: urllib.parse.quote(str(s), safe="-_.~")
    q = "&".join(f"{enc(k)}={enc(v)}" for k, v in sorted((query or {}).items()))
    host = urllib.parse.urlsplit(URL).netloc
    now = datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")
    sha = hashlib.sha256(body).hexdigest()
    head = {"host": host, "x-amz-content-sha256": sha, "x-amz-date": now}
    if body:
        head["content-md5"] = base64.b64encode(hashlib.md5(body).digest()).decode()
    names = ";".join(sorted(head))
    request = "\n".join([method, path, q, *(f"{k}:{head[k]}" for k in sorted(head)), "", names, sha])
    scope = f"{now[:8]}/{REGION}/s3/aws4_request"
    text = "\n".join(["AWS4-HMAC-SHA256", now, scope, hashlib.sha256(request.encode()).hexdigest()])
    k = ("AWS4" + who[1]).encode()
    for part in scope.split("/"):
        k = hmac.new(k, part.encode(), hashlib.sha256).digest()
    sig = hmac.new(k, text.encode(), hashlib.sha256).hexdigest()
    head["Authorization"] = f"AWS4-HMAC-SHA256 Credential={who[0]}/{scope}, SignedHeaders={names}, Signature={sig}"
    r = urllib.request.Request(URL + path + ("?" + q if q else ""), data=body or None, method=method, headers=head)
    try:
        with urllib.request.urlopen(r, context=TLS, timeout=20) as a:
            return a.status, a.headers, a.read()
    except urllib.error.HTTPError as e:
        return e.code, e.headers, e.read()


def check(what, good, seen=""):
    global bad
    bad += not good
    print(f"  {'PASS' if good else 'FAIL'}  {what}" + ("" if good else f": {seen}"))


def denied(what, answer):
    # Only a clear no counts. Another error could be a mistake of this script.
    check(what, answer[0] == 403, f"{answer[0]} {answer[2][:200]!r}")


def entries(who, query, tags):
    """All entries of a list, page by page."""
    out, more = [], {}
    while True:
        status, _, body = call(who, "GET", query={**query, **more})
        if status != 200:
            raise SystemExit(f"cannot list: {status} {body[:300]!r}")
        root = ET.fromstring(body)
        text = lambda e, n: next((c.text for c in e if c.tag.split("}")[-1] == n), None)
        out += [(e.tag.split("}")[-1], text(e, "Key"), text(e, "VersionId")) for e in root if e.tag.split("}")[-1] in tags]
        if text(root, "IsTruncated") != "true":
            return out
        more = {"continuation-token": text(root, "NextContinuationToken")} if "list-type" in query else {
            "key-marker": text(root, "NextKeyMarker"), "version-id-marker": text(root, "NextVersionIdMarker")}


def policy(prefix_rule):
    arn = f"arn:aws:s3:::{BUCKET}"
    listing = {"Effect": "Allow", "Principal": {"AWS": [PG[0], READ[0]]}, "Action": ["s3:ListBucket", "s3:ListBucketVersions"], "Resource": arn}
    if prefix_rule:
        listing["Condition"] = {"StringLike": {"s3:prefix": ["pg/*"]}}
    objects = ["s3:GetObject", "s3:GetObjectVersion", "s3:PutObject", "s3:DeleteObject", "s3:AbortMultipartUpload"]
    return json.dumps({"Version": "2012-10-17", "Statement": [
        listing, {"Effect": "Allow", "Principal": {"AWS": [PG[0]]}, "Action": objects, "Resource": arn + "/pg/*"},
        {"Effect": "Allow", "Principal": {"AWS": [READ[0]]}, "Action": objects[:2], "Resource": arn + "/pg/*"},
        # As `kermanich backup-server` allows it: only the reader says that a backup is good.
        {"Effect": "Allow", "Principal": {"AWS": [READ[0]]}, "Action": ["s3:PutObject"], "Resource": arn + "/good/pg/*"},
        {"Effect": "Allow", "Principal": {"AWS": [PG[0], READ[0]]}, "Action": ["s3:GetObject"], "Resource": arn + "/server/status"}]}).encode()


VERSIONS = b'<VersioningConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Status>%s</Status></VersioningConfiguration>'
LIFECYCLE = (b'<LifecycleConfiguration xmlns="http://s3.amazonaws.com/doc/2006-03-01/"><Rule><ID>old</ID><Filter><Prefix></Prefix></Filter>'
             b"<Status>Enabled</Status><NoncurrentVersionExpiration><NoncurrentDays>30</NoncurrentDays></NoncurrentVersionExpiration></Rule></LifecycleConfiguration>")


def rights():
    ok = lambda what, a: check(what, a[0] in (200, 204), f"{a[0]} {a[2][:300]!r}")
    ok("(root) makes a bucket", call(ROOT, "PUT"))
    ok("(root) switches versions on", call(ROOT, "PUT", query={"versioning": ""}, body=VERSIONS % b"Enabled"))
    check("(root) and reads it back", b"Enabled" in call(ROOT, "GET", query={"versioning": ""})[2])
    ok("(root) the mark of a backup server of ours", call(ROOT, "PUT", "server/status", body=b"{}"))
    ok("(root) an object of another database", call(ROOT, "PUT", "other/secret", body=b"theirs"))
    a = call(ROOT, "PUT", query={"policy": ""}, body=policy(True))
    ok("(root) a rule that also limits the listing to a folder", a)
    if a[0] not in (200, 204):
        ok("(root) the rule without that", call(ROOT, "PUT", query={"policy": ""}, body=policy(False)))
    a = call(ROOT, "PUT", query={"lifecycle": ""}, body=LIFECYCLE)
    print(f"  NOTE  a rule that removes hidden versions after 30 days: {'accepted' if a[0] in (200, 204) else 'refused'} ({a[0]})")

    ok("writes", call(PG, "PUT", "pg/x", body=b"one"))
    ok("writes over it", call(PG, "PUT", "pg/x", body=b"two"))
    ok("deletes it", call(PG, "DELETE", "pg/x"))
    check("it is gone for a plain read", call(PG, "GET", "pg/x")[0] == 404)
    all_ = entries(PG, {"versions": "", "prefix": "pg/x"}, ("Version", "DeleteMarker"))
    check("both versions and the mark of the delete are there", sorted(k for k, _, _ in all_) == ["DeleteMarker", "Version", "Version"], all_)
    ids = [v for k, _, v in all_ if k == "Version"]
    old = {call(PG, "GET", "pg/x", {"versionId": v})[2]: v for v in ids}
    check("both can still be read", set(old) == {b"one", b"two"}, old)
    if not ids:
        raise SystemExit("no versions, so the rest proves nothing")
    denied("may not delete a version", call(PG, "DELETE", "pg/x", {"versionId": ids[0]}))
    many = f"<Delete><Object><Key>pg/x</Key><VersionId>{ids[0]}</VersionId></Object></Delete>".encode()
    a = call(PG, "POST", query={"delete": ""}, body=many)
    check("nor in a list of deletes", a[0] == 403 or b"AccessDenied" in a[2], f"{a[0]} {a[2][:300]!r}")
    denied("may not switch versions off", call(PG, "PUT", query={"versioning": ""}, body=VERSIONS % b"Suspended"))
    denied("may not change the rules", call(PG, "PUT", query={"policy": ""}, body=policy(False)))
    denied("nor remove them", call(PG, "DELETE", query={"policy": ""}))
    a = call(PG, "PUT", query={"lifecycle": ""}, body=LIFECYCLE)
    if a[0] == 501:
        print("  NOTE  this server knows no lifecycle rules at all, so old versions pile up until somebody removes them")
    else:
        denied("may not change the lifecycle", a)
    denied("may not delete the bucket", call(PG, "DELETE"))
    denied("may not read another database", call(PG, "GET", "other/secret"))
    denied("may not write there", call(PG, "PUT", "other/secret", body=b"mine"))
    denied("may not list there", call(PG, "GET", query={"list-type": "2", "prefix": "other/"}))
    denied("may not list everything", call(PG, "GET", query={"list-type": "2"}))
    ok("the login for restores reads", call(READ, "GET", "pg/x", {"versionId": ids[0]}))
    denied("it may not write", call(READ, "PUT", "pg/y", body=b"mine"))
    denied("nor delete", call(READ, "DELETE", "pg/x"))
    denied("nor read another database", call(READ, "GET", "other/secret"))
    still = {call(PG, "GET", "pg/x", {"versionId": v})[2] for v in ids}
    check("after all that both versions are there", still == {b"one", b"two"}, still)
    a = call(ROOT, "DELETE", "pg/x", {"versionId": ids[0]})
    check("(control) root can delete a version", a[0] == 204 and call(ROOT, "GET", "pg/x", {"versionId": ids[0]})[0] == 404, a[0])


def wipe():
    keys = [k for _, k, _ in entries(PG, {"list-type": "2", "prefix": "pg/"}, ("Contents",))]
    gone = sum(call(PG, "DELETE", k)[0] == 204 for k in keys)
    left = entries(PG, {"list-type": "2", "prefix": "pg/"}, ("Contents",))
    check(f"a thief with the login removes all {len(keys)} objects", len(keys) > 0 and gone == len(keys) and not left, (gone, left[:3]))


{"rights": rights, "wipe": wipe}[sys.argv[1]]()
sys.exit(bool(bad))
