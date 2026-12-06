"""Exercise the two Python compatibility cases against the shared fixture."""

import json
import os
import sys
from datetime import datetime, timedelta
from pathlib import Path

from paperplanes import DpopKey, PaperplanesClient, PaperplanesError, RuntimeBinding


def main():
    contract = json.loads(Path(sys.argv[1]).read_text(encoding="utf-8"))
    smoke = contract["smoke"]
    options = dict(base_url=os.environ["PP_TEST_CONTROL"], allow_insecure_loopback=True, timeout_seconds=30)
    origin = os.environ["PP_TEST_DATA"]
    client = PaperplanesClient(api_key=os.environ["PP_TEST_WORK_KEY"],
                               runtime_origins={origin: os.environ["PP_TEST_CA"]}, **options)
    cleanup = PaperplanesClient(api_key=os.environ["PP_TEST_DELETE_KEY"], **options)

    for mapping in contract["mappings"]:
        if mapping["language"] != "python":
            continue
        provider, operations, example = mapping["provider"], mapping["operations"], mapping["example"]
        lease_seconds = example.get("create_lease", smoke["create_timeout_seconds"])
        if operations["create"].get("unit") == "milliseconds":
            lease_seconds //= 1000
        command_ms = example["command_timeout"] * (1000 if operations["exec"]["unit"] == "seconds" else 1)
        created = client.create_sandbox({
            "profile_id": smoke["profile_id"], "timeout_seconds": lease_seconds,
            "metadata": {"migration": f"{provider}-python"}, "access": {"operations": smoke["data_operations"]},
        })
        sandbox_id = created.sandbox["id"]
        try:
            assert created.runtime is not None
            binding = created.runtime.binding
            runtime = client.open_runtime(RuntimeBinding(binding.sandbox_id, binding.origin, binding.grant_id,
                                                         DpopKey.from_pkcs8(binding.key.export_pkcs8())))
            result = runtime.exec(smoke["argv"], timeout_ms=command_ms)
            assert (result["exit_code"], result["stdout"], result["stderr"]) == (
                smoke["exit_code"], smoke["stdout"], smoke["stderr"],
            )
            contents = bytes.fromhex(smoke["bytes_hex"])
            runtime.upload_file(smoke["guest_path"], contents)
            assert runtime.download_file(smoke["guest_path"]) == contents
            if operations["lease"]["status"] == "conditional":
                original = datetime.fromisoformat(created.sandbox["expires_at"].replace("Z", "+00:00"))
                expiry = original + timedelta(seconds=smoke["lease_extension_seconds"])
                updated = client.patch_sandbox(sandbox_id, {"expires_at": expiry.isoformat().replace("+00:00", "Z")},
                                               etag=created.etag)
                assert datetime.fromisoformat(updated.sandbox["expires_at"].replace("Z", "+00:00")) == expiry
        finally:
            cleanup.delete_sandbox(sandbox_id)
            try:
                client.get_sandbox(sandbox_id)
            except PaperplanesError as error:
                assert error.code == "not_found", error
            else:
                raise AssertionError("Deleted sandbox remained visible")
        print(f"{provider}/python passed", flush=True)


if __name__ == "__main__":
    main()
