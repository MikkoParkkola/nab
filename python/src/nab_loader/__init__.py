# SPDX-License-Identifier: AGPL-3.0-only
# nab by Mikko Parkkola, https://github.com/MikkoParkkola/nab. Additional term: see NOTICE.

"""nab-loader: LangChain and LlamaIndex document loaders powered by nab."""

from nab_loader.core import NabLoader

__all__ = ["NabLoader"]

try:
    from nab_loader.langchain import NabWebLoader

    __all__.append("NabWebLoader")
except ImportError:
    pass

try:
    from nab_loader.llamaindex import NabWebReader

    __all__.append("NabWebReader")
except ImportError:
    pass
