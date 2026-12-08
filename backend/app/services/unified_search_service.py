"""Unified hybrid search orchestrator coordinating web and personal search concurrently."""

import asyncio
import logging
import sqlite3
import time

from app.core.exceptions import AppError, ExternalSearchError
from app.schemas.search import (
    PersonalSearchResultSchema,
    SearchSourceErrorSchema,
    SearchType,
    UnifiedSearchResponse,
    WebSearchResultSchema,
)
from app.services.personal_search_service import PersonalSearchService
from app.services.web_search_service import PRIVACY_NOTICE, WebSearchService

logger = logging.getLogger(__name__)


class UnifiedSearchService:
    """Executes web, personal, or concurrent hybrid search with partial-failure resilience."""

    def __init__(
        self,
        web_search_service: WebSearchService,
        personal_search_service: PersonalSearchService,
        safe_search: str = "moderate",
    ) -> None:
        self._web_service = web_search_service
        self._personal_service = personal_search_service
        self._safe_search = safe_search

    async def search(
        self,
        query: str,
        search_type: SearchType = "all",
        page: int = 1,
        limit: int = 20,
        file_type: str | None = None,
    ) -> UnifiedSearchResponse:
        """Run web, personal, or both searches and combine categorized results."""
        started = time.perf_counter()

        if search_type == "web":
            web_resp = await self._web_service.search_web(
                query=query,
                page=page,
                limit=limit,
                safe_search=self._safe_search,
            )
            return UnifiedSearchResponse(
                query=query,
                search_type="web",
                page=page,
                limit=limit,
                web_results=web_resp.results,
                personal_results=[],
                total_web_results=web_resp.total_results,
                total_personal_results=0,
                total_results=web_resp.total_results,
                duration_ms=web_resp.duration_ms,
                source_errors=[],
                privacy_notice=web_resp.privacy_notice,
            )

        if search_type == "personal":
            personal_resp = await asyncio.to_thread(
                self._personal_service.search_personal,
                query=query,
                page=page,
                limit=limit,
                file_type=file_type,
            )
            return UnifiedSearchResponse(
                query=query,
                search_type="personal",
                page=page,
                limit=limit,
                web_results=[],
                personal_results=personal_resp.results,
                total_web_results=0,
                total_personal_results=personal_resp.total_results,
                total_results=personal_resp.total_results,
                duration_ms=personal_resp.duration_ms,
                source_errors=[],
                privacy_notice=None,
            )

        # Hybrid mode ("all"): execute web and personal searches concurrently.
        web_task = self._web_service.search_web(
            query=query,
            page=page,
            limit=limit,
            safe_search=self._safe_search,
        )
        personal_task = asyncio.to_thread(
            self._personal_service.search_personal,
            query=query,
            page=page,
            limit=limit,
            file_type=file_type,
        )
        web_outcome, personal_outcome = await asyncio.gather(
            web_task,
            personal_task,
            return_exceptions=True,
        )

        web_results: list[WebSearchResultSchema] = []
        personal_results: list[PersonalSearchResultSchema] = []
        total_web = 0
        total_personal = 0
        source_errors: list[SearchSourceErrorSchema] = []
        privacy_notice: str | None = PRIVACY_NOTICE

        if isinstance(web_outcome, BaseException):
            source_errors.append(_to_source_error("web", web_outcome))
            logger.warning("Hybrid search web source failed: %s", web_outcome)
        else:
            web_results = web_outcome.results
            total_web = web_outcome.total_results
            privacy_notice = web_outcome.privacy_notice

        if isinstance(personal_outcome, BaseException):
            source_errors.append(_to_source_error("personal", personal_outcome))
            logger.warning("Hybrid search personal source failed: %s", personal_outcome)
        else:
            personal_results = personal_outcome.results
            total_personal = personal_outcome.total_results

        # If both sources failed in hybrid mode, surface an error rather than empty success.
        if len(source_errors) == 2:
            combined = "; ".join(f"{err.source}: {err.message}" for err in source_errors)
            raise ExternalSearchError(
                f"Both web and personal search failed ({combined}).",
                status_code=502,
                code="all_sources_failed",
            )

        duration_ms = max(1, round((time.perf_counter() - started) * 1000))
        return UnifiedSearchResponse(
            query=query,
            search_type="all",
            page=page,
            limit=limit,
            web_results=web_results,
            personal_results=personal_results,
            total_web_results=total_web,
            total_personal_results=total_personal,
            total_results=total_web + total_personal,
            duration_ms=duration_ms,
            source_errors=source_errors,
            privacy_notice=privacy_notice,
        )


def _to_source_error(
    source: str, exc: BaseException
) -> SearchSourceErrorSchema:
    if isinstance(exc, AppError):
        return SearchSourceErrorSchema(
            source=source,  # type: ignore[arg-type]
            code=exc.code,
            message=exc.message,
        )
    if isinstance(exc, sqlite3.Error):
        return SearchSourceErrorSchema(
            source=source,  # type: ignore[arg-type]
            code="personal_database_error",
            message="Local document index could not be queried.",
        )
    return SearchSourceErrorSchema(
        source=source,  # type: ignore[arg-type]
        code="source_error",
        message=str(exc) or f"{source} search failed.",
    )
