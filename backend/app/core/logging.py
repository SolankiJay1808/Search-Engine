"""Centralized logging configuration with default search-query redaction."""

import logging
import re

_QUERY_PARAM_RE = re.compile(r"([?&](?:q|query)=)([^&\s\"']+)", re.IGNORECASE)


class RedactingQueryFilter(logging.Filter):
    """Redact sensitive search query parameters (?q=...) from log records by default."""

    def filter(self, record: logging.LogRecord) -> bool:
        try:
            formatted = record.getMessage()
        except Exception:
            formatted = str(record.msg)

        if "q=" in formatted or "query=" in formatted:
            record.msg = _QUERY_PARAM_RE.sub(r"\1[REDACTED]", formatted)
            record.args = None
        return True


def configure_logging(level: str = "INFO", log_search_queries: bool = False) -> None:
    """Configure root, httpx, and uvicorn access loggers with optional query redaction."""
    numeric_level = getattr(logging, level.upper(), logging.INFO)
    root_logger = logging.getLogger()

    if not root_logger.handlers:
        logging.basicConfig(
            level=numeric_level,
            format="%(asctime)s | %(levelname)s | %(name)s | %(message)s",
        )
    else:
        root_logger.setLevel(numeric_level)

    targets: list[logging.Filterer] = [
        *root_logger.handlers,
        root_logger,
        logging.getLogger("uvicorn.access"),
        logging.getLogger("httpx"),
        logging.getLogger("httpx._client"),
    ]
    for target in targets:
        existing_filters = [f for f in target.filters if isinstance(f, RedactingQueryFilter)]
        if log_search_queries:
            for f in existing_filters:
                target.removeFilter(f)
        elif not existing_filters:
            target.addFilter(RedactingQueryFilter())
