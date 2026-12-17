"""Validate the resolved production graph, not package-name substring output."""
import argparse
import json
from pathlib import Path


def validate(metadata, product):
    expected = {"client": "evoparseq-client", "host": "evoparseq-host"}[product]
    packages = {p["id"]: p for p in metadata["packages"]}
    nodes = {n["id"]: n for n in metadata["resolve"]["nodes"]}
    root = metadata["resolve"]["root"]
    if root not in packages or packages[root]["name"] != expected:
        raise ValueError("Wrong product root in Cargo metadata")
    if metadata["workspace_members"] != [root]:
        raise ValueError("Product must own a separate workspace")
    pending, visited = [root], set()
    while pending:
        current = pending.pop()
        if current in visited:
            continue
        if current not in nodes or current not in packages:
            raise ValueError("Incomplete resolved dependency graph")
        visited.add(current)
        for dependency in nodes[current]["deps"]:
            if any(k["kind"] in (None, "build") for k in dependency["dep_kinds"]):
                pending.append(dependency["pkg"])
    names = {packages[i]["name"] for i in visited}
    forbidden = {"webrtc", "evoparseq-host-interop", "evoparseq-lowlat", "libopus_sys"}
    forbidden.update(name for name in names if name.startswith("lowlat-"))
    if names & forbidden:
        raise ValueError("Legacy protocol/runtime dependency: " + ", ".join(sorted(names & forbidden)))
    required = {"evoparseq-core", "webrtc-ice", "turn", "dtls"}
    if not required <= names:
        raise ValueError("Required common protocol/ICE/security dependency missing")
    cores = [nodes[i] for i in visited if packages[i]["name"] == "evoparseq-core"]
    if len(cores) != 1:
        raise ValueError("Ambiguous common core")
    host_features = {"host-capture", "devices", "nvenc", "native-encoders"}
    if product == "client":
        if host_features & set(cores[0]["features"]):
            raise ValueError("Host adapter features leaked into the client")
        forbidden_host = {"evoparseq-host", "evoparseq-native-encode-sys", "mini-nvcodec", "rubylight-vdisplay-proto", "rubylight-vgamepad-proto"}
        if names & forbidden_host:
            raise ValueError("Host-only implementation leaked into the client")
    else:
        if "host-capture" not in cores[0]["features"]:
            raise ValueError("Host capture adapter missing")
        if names & {"iced", "egui", "eframe", "evoparseq-client", "image"}:
            raise ValueError("GUI/decoder application dependency leaked into the host")
    return names


if __name__ == "__main__":
    parser = argparse.ArgumentParser()
    parser.add_argument("product", choices=("client", "host"))
    parser.add_argument("metadata", type=Path)
    args = parser.parse_args()
    names = validate(json.loads(args.metadata.read_text(encoding="utf-8-sig")), args.product)
    print(f"Verified {args.product} production graph: {len(names)} packages")
