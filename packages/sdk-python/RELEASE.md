# Python SDK release

After PyPI approves the organization, open [PyPI account publishing](https://pypi.org/manage/account/publishing/)
and add a pending GitHub Actions publisher for the first release.

| PyPI field | Value |
| --- | --- |
| PyPI project name | `paperplanes-sdk` |
| Owner | `Lasdw6` |
| Repository name | `Paperplanes` |
| Workflow name | `sdk-python-release.yml` |
| Environment name | `pypi` |

In GitHub, configure the `pypi` environment for `Lasdw6/Paperplanes`. Permit
deployment from the `sdk-python-v*` release tags. The publishing job obtains
credentials via OIDC and fails if PyPI has no matching publisher.

Once the release changes are on `main` and the publisher is configured, push
`sdk-python-v0.1.0` at the release commit. The workflow verifies that the tag
matches `pyproject.toml` and publishes the wheel and source distribution after
both Python test jobs pass. After verifying the release on PyPI, switch the
installation section in the SDK README to `python -m pip install paperplanes-sdk`.
