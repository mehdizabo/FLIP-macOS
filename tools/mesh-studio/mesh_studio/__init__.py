"""mesh-studio: local pipeline from image to mesh and from mesh to clean mesh.

The package exposes the orchestration used by the ``python -m mesh_studio``
CLI. The heavy stages (generation, retopology, texturing, upscaling, part
splitting) remain separate processes or modules: only the chain is composed
here.
"""

from .pipeline import (
    MANIFEST_NAME,
    TARGET_MAX,
    TARGET_MAX_HIGH_DETAIL,
    TARGET_MIN,
    VERSION,
    Options,
    Pipeline,
    PipelineError,
    StageError,
    UsageError,
    validate_request,
)

__version__ = VERSION

__all__ = [
    "MANIFEST_NAME",
    "TARGET_MAX",
    "TARGET_MAX_HIGH_DETAIL",
    "TARGET_MIN",
    "VERSION",
    "Options",
    "Pipeline",
    "PipelineError",
    "StageError",
    "UsageError",
    "validate_request",
    "__version__",
]
