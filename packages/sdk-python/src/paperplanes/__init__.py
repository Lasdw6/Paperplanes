from importlib import metadata as _metadata

from ._protocol import DpopKey, OutcomeUnknownError, PaperplanesError
from .client import (
    CreateHandle, CreateRecoveryError, CreatedSandbox, PaperplanesClient, Placement, RuntimeBinding, RuntimeSandbox,
    SandboxVersion,
)
from .sandbox import Sandbox

try:
    __version__ = _metadata.version("paperplanes-sdk")
except (_metadata.PackageNotFoundError, OSError):
    __version__ = "0+unknown"

__all__ = [
    "CreateHandle", "CreateRecoveryError", "CreatedSandbox", "DpopKey", "OutcomeUnknownError", "PaperplanesClient", "PaperplanesError",
    "Placement", "RuntimeBinding", "RuntimeSandbox", "Sandbox", "SandboxVersion", "__version__",
]
