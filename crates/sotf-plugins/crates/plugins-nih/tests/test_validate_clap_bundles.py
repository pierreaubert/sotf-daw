import unittest

from validate_clap_bundles import check_results


class ValidatorReports(unittest.TestCase):
    plugin = "org.spinorama.sotf.gain"

    def test_current_checks_expected_instance_and_library(self):
        def row(name, status="success", target=None):
            test = {"test": name}
            if target is not None:
                test["plugin_id"] = target
            kind = "plugin-library" if target is None else "plugin-instance"
            return {"test": {kind: test}, "status": {"code": status}}

        audio = "process-audio-basic-out-of-place"
        results = [row(name, target=self.plugin) for name in (
            "descriptor-consistency", audio, "state-reproducibility-basic",
        )]
        self.assertEqual(check_results({"results": results}, self.plugin), [])
        results[1] = row(audio, target="another.plugin")
        results.append(row("factory-create", "failed"))
        results.append(row("param-fuzz-bounds", "crashed", self.plugin))
        self.assertEqual(check_results({"results": results}, self.plugin), ["factory-create", "param-fuzz-bounds", audio])

    def test_legacy_checks_required_status_and_library(self):
        audio = "process-audio-out-of-place-basic"
        checks = [{"name": name, "status": {"code": "success"}} for name in (
            "descriptor-consistency", audio, "state-reproducibility-basic",
        )]
        library = []
        report = {"plugin-library-tests": {"gain.clap": library}, "plugin-tests": {self.plugin: checks}}
        self.assertEqual(check_results(report, self.plugin), [])
        checks[1]["status"]["code"] = "skipped"
        library.append({"name": "factory-create", "status": {"code": "crashed"}})
        self.assertEqual(check_results(report, self.plugin), ["factory-create", audio])
