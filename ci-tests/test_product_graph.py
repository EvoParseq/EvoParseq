import unittest
from product_graph import validate


def graph(product="client", extra=(), features=()):
    names = ["evoparseq-" + product, "evoparseq-core", "webrtc-ice", "turn", "dtls", *extra]
    return {
        "packages": [{"id": n, "name": n} for n in names],
        "workspace_members": [names[0]],
        "resolve": {
            "root": names[0],
            "nodes": [{
                "id": n, "features": list(features) if n == "evoparseq-core" else [],
                "deps": [{"pkg": d, "dep_kinds": [{"kind": None}]} for d in names[1:]] if n == names[0] else [],
            } for n in names],
        },
    }


class ProductGraphTests(unittest.TestCase):
    def test_standard_ice_is_not_mistaken_for_a_legacy_application(self):
        self.assertIn("webrtc-ice", validate(graph(), "client"))
        self.assertIn("turn", validate(graph("host", features=("host-capture",)), "host"))

    def test_legacy_and_host_features_are_rejected_in_client(self):
        for package in ("webrtc", "lowlat-client", "evoparseq-host-interop", "mini-nvcodec", "rubylight-vdisplay-proto", "rubylight-vgamepad-proto"):
            with self.subTest(package=package), self.assertRaises(ValueError):
                validate(graph(extra=(package,)), "client")
        for feature in ("host-capture", "devices", "nvenc", "native-encoders"):
            with self.subTest(feature=feature), self.assertRaises(ValueError):
                validate(graph(features=(feature,)), "client")

    def test_host_requires_capture_and_rejects_gui(self):
        with self.assertRaises(ValueError):
            validate(graph("host"), "host")
        for package in ("iced", "egui", "eframe", "evoparseq-client"):
            with self.subTest(package=package), self.assertRaises(ValueError):
                validate(graph("host", (package,), ("host-capture",)), "host")

    def test_transitive_build_dependencies_are_checked_but_dev_tools_are_separate(self):
        data = graph(extra=("lowlat-client",))
        data["resolve"]["nodes"][0]["deps"][-1]["dep_kinds"] = [{"kind": "dev"}]
        validate(data, "client")
        core = data["resolve"]["nodes"][1]
        core["deps"] = [{"pkg": "lowlat-client", "dep_kinds": [{"kind": "build"}]}]
        with self.assertRaises(ValueError):
            validate(data, "client")

    def test_incomplete_or_wrong_graph_fails_closed(self):
        data = graph()
        data["resolve"]["nodes"].pop()
        with self.assertRaises(ValueError):
            validate(data, "client")
        with self.assertRaises(ValueError):
            validate(graph("host"), "client")
        data = graph()
        data["resolve"]["nodes"][0]["deps"].pop()
        with self.assertRaises(ValueError):
            validate(data, "client")


    def test_product_workspace_cannot_absorb_shared_library_members(self):
        data = graph()
        data["workspace_members"].append("evoparseq-core")
        with self.assertRaises(ValueError):
            validate(data, "client")
        data = graph("host", features=("host-capture",))
        data["workspace_members"] = []
        with self.assertRaises(ValueError):
            validate(data, "host")


if __name__ == "__main__":
    unittest.main()
