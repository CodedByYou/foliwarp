# Verify the published engine archive before rebuilding the Node adapter.
import hashlib, pathlib, urllib.request, tarfile, io, sys
hashes = {'linux-x64-gnu': '00d989161d40ff3e688895d7427afae53f72813919d525d5b8dd70953635f0dc', 'win32-x64': 'bfbff8de09975bea8b68192cb530c5bf02538e1fc0392626b7065214f0c0fe7c', 'linux-arm64-gnu': '762e20ed6824122f891c35ffe2759fe139031686c0be0f8647f3c4d0c7a23f1e'}
target = sys.argv[1]
url = f"https://registry.npmjs.org/@codedbyyou/foliwarp-{target}/-/foliwarp-{target}-0.1.1-preview.9.tgz"
with urllib.request.urlopen(url, timeout=60) as response:
    archive = response.read()
if hashlib.sha256(archive).hexdigest() != hashes[target]:
    raise ValueError("Archive checksum mismatch")
dest = pathlib.Path("native")
dest.mkdir()
with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
    for file in ("Notices.txt", "foliwarp_native.dll" if target == "win32-x64" else "libfoliwarp_native.so"):
        (dest / file).write_bytes(tar.extractfile("package/" + file).read())
