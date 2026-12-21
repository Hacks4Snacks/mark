from __future__ import annotations

import argparse
import hashlib
import html
import json
import math
import os
import re
import urllib.error
import urllib.request
from dataclasses import dataclass
from datetime import date
from html.parser import HTMLParser
from pathlib import Path
from typing import Any, cast

REPO_ROOT = Path(__file__).resolve().parents[1]
REGISTRY_PATH = REPO_ROOT / "model_pricing.json"
VALID_STATUSES = {"active", "deprecated", "retired", "fallback"}
VALID_AUDIT_FIELDS = {
    "input",
    "output",
    "cached_input",
    "cache_write_5m",
}
SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
VALID_SOURCE_FORMATS = {"embedded", "text", "visible"}


class RegistryError(ValueError):
    pass


@dataclass(frozen=True)
class RegistryValidation:
    warnings: tuple[str, ...] = ()
    errors: tuple[str, ...] = ()

    def raise_for_errors(self) -> None:
        if self.errors:
            raise RegistryError("; ".join(self.errors))


def normalise_model_name(name: str) -> str:
    return name.lower().replace(".", "-").replace("_", "-")


def _parse_registry_date(value: object, field: str, errors: list[str]) -> date | None:
    if not isinstance(value, str):
        errors.append(f"{field} must be an ISO date")
        return None
    try:
        return date.fromisoformat(value)
    except ValueError:
        errors.append(f"{field} must be an ISO date")
        return None


def validate_registry(
    data: object,
    *,
    today: date | None = None,
    enforce_freshness: bool = False,
) -> RegistryValidation:
    warnings: list[str] = []
    errors: list[str] = []
    if not isinstance(data, dict):
        return RegistryValidation(errors=("top level must be an object",))
    root = cast(dict[object, object], data)

    if root.get("schema_version") != 1:
        errors.append("schema_version must be 1")
    revision = root.get("revision")
    if not isinstance(revision, str) or not revision.strip():
        errors.append("revision must be a non-empty string")
    verified_at = _parse_registry_date(root.get("verified_at"), "verified_at", errors)

    warn_after = root.get("warn_after_days")
    fail_after = root.get("fail_after_days")
    if (
        not isinstance(warn_after, int)
        or isinstance(warn_after, bool)
        or warn_after < 1
    ):
        errors.append("warn_after_days must be a positive integer")
    if (
        not isinstance(fail_after, int)
        or isinstance(fail_after, bool)
        or fail_after < 1
    ):
        errors.append("fail_after_days must be a positive integer")
    if (
        isinstance(warn_after, int)
        and isinstance(fail_after, int)
        and fail_after <= warn_after
    ):
        errors.append("fail_after_days must be greater than warn_after_days")

    providers = root.get("providers")
    provider_names: set[str] = set()
    if not isinstance(providers, dict) or not providers:
        errors.append("providers must be a non-empty object")
    else:
        for raw_name, raw_provider in providers.items():
            if not isinstance(raw_name, str) or not raw_name:
                errors.append("provider names must be non-empty strings")
                continue
            provider_names.add(raw_name)
            if not isinstance(raw_provider, dict):
                errors.append(f"provider {raw_name!r} must be an object")
                continue
            source = raw_provider.get("official_pricing_url")
            if source is not None and (
                not isinstance(source, str) or not source.startswith("https://")
            ):
                errors.append(
                    f"provider {raw_name!r} official_pricing_url must be HTTPS or null"
                )
            source_hash = raw_provider.get("pricing_page_sha256")
            if source is not None and (
                not isinstance(source_hash, str) or not SHA256_RE.fullmatch(source_hash)
            ):
                errors.append(
                    f"provider {raw_name!r} pricing_page_sha256 must be a SHA-256"
                )
            audit_url = raw_provider.get("audit_url")
            if source is not None and (
                not isinstance(audit_url, str) or not audit_url.startswith("https://")
            ):
                errors.append(f"provider {raw_name!r} audit_url must be HTTPS")
            audit_format = raw_provider.get("audit_format")
            if source is not None and audit_format not in VALID_SOURCE_FORMATS:
                errors.append(
                    f"provider {raw_name!r} audit_format must be embedded, text, or visible"
                )
            audit_start = raw_provider.get("audit_start")
            if source is not None and (
                not isinstance(audit_start, str) or not audit_start
            ):
                errors.append(
                    f"provider {raw_name!r} audit_start must be a non-empty string"
                )
            audit_end = raw_provider.get("audit_end")
            if audit_end is not None and (
                not isinstance(audit_end, str) or not audit_end
            ):
                errors.append(
                    f"provider {raw_name!r} audit_end must be a non-empty string"
                )
            required_markers = raw_provider.get("required_markers", [])
            if source is not None and (
                not isinstance(required_markers, list)
                or not required_markers
                or not all(
                    isinstance(marker, str) and marker for marker in required_markers
                )
            ):
                errors.append(
                    f"provider {raw_name!r} required_markers must be non-empty strings"
                )
            prefixes = raw_provider.get("discovery_prefixes", [])
            if not isinstance(prefixes, list) or not all(
                isinstance(prefix, str) and prefix for prefix in prefixes
            ):
                errors.append(
                    f"provider {raw_name!r} discovery_prefixes must be strings"
                )

    models = root.get("models")
    if not isinstance(models, dict) or not models:
        errors.append("models must be a non-empty object")
        models = {}

    normalised_names: dict[str, str] = {}
    for raw_name, raw_spec in models.items():
        if not isinstance(raw_name, str) or not raw_name:
            errors.append("model names must be non-empty strings")
            continue
        if not isinstance(raw_spec, dict):
            errors.append(f"model {raw_name!r} must be an object")
            continue
        spec = cast(dict[object, object], raw_spec)
        provider = spec.get("provider")
        if provider not in provider_names:
            errors.append(f"model {raw_name!r} has unknown provider {provider!r}")
        status = spec.get("status")
        if status not in VALID_STATUSES:
            errors.append(f"model {raw_name!r} has invalid status {status!r}")
        audit = spec.get("audit", True)
        if not isinstance(audit, bool):
            errors.append(f"model {raw_name!r} audit must be boolean")
        ignored_fields = spec.get("litellm_ignore_fields", [])
        if not isinstance(ignored_fields, list) or not all(
            field in VALID_AUDIT_FIELDS for field in ignored_fields
        ):
            errors.append(
                f"model {raw_name!r} litellm_ignore_fields contains invalid fields"
            )

        names: list[str] = [raw_name]
        aliases = spec.get("aliases", [])
        if not isinstance(aliases, list) or not all(
            isinstance(alias, str) and alias for alias in aliases
        ):
            errors.append(f"model {raw_name!r} aliases must be non-empty strings")
        else:
            names.extend(cast(list[str], aliases))
        for name in names:
            normalised = normalise_model_name(name)
            prior = normalised_names.get(normalised)
            if prior is not None:
                errors.append(
                    f"model name {name!r} collides with {prior!r} after normalisation"
                )
            else:
                normalised_names[normalised] = name

        pricing = spec.get("pricing")
        if not isinstance(pricing, dict):
            errors.append(f"model {raw_name!r} pricing must be an object")
        else:
            for field in ("input", "output", "cached_input"):
                value = pricing.get(field)
                if (
                    isinstance(value, bool)
                    or not isinstance(value, (int, float))
                    or not math.isfinite(value)
                    or value < 0
                ):
                    errors.append(
                        f"model {raw_name!r} pricing.{field} must be finite and non-negative"
                    )
            for field in ("cache_write_5m", "cache_write_1h"):
                if field not in pricing:
                    continue
                value = pricing[field]
                if (
                    isinstance(value, bool)
                    or not isinstance(value, (int, float))
                    or not math.isfinite(value)
                    or value < 0
                ):
                    errors.append(
                        f"model {raw_name!r} pricing.{field} must be finite and non-negative"
                    )
            if "cache_write_1h" in pricing and "cache_write_5m" not in pricing:
                errors.append(
                    f"model {raw_name!r} cache_write_1h requires cache_write_5m"
                )

        for field in ("effective_from", "effective_until", "review_after"):
            value = spec.get(field)
            if value is not None:
                parsed = _parse_registry_date(
                    value, f"model {raw_name!r} {field}", errors
                )
                if (
                    enforce_freshness
                    and field == "review_after"
                    and parsed is not None
                    and today is not None
                    and today >= parsed
                ):
                    errors.append(
                        f"model {raw_name!r} review date {parsed.isoformat()} is due"
                    )

    if enforce_freshness and today is not None and verified_at is not None:
        age = (today - verified_at).days
        if age < 0:
            errors.append(f"verified_at {verified_at.isoformat()} is in the future")
        elif isinstance(fail_after, int) and age > fail_after:
            errors.append(
                f"registry is {age} days old (failure threshold: {fail_after})"
            )
        elif isinstance(warn_after, int) and age > warn_after:
            warnings.append(
                f"registry is {age} days old (warning threshold: {warn_after})"
            )

    return RegistryValidation(tuple(warnings), tuple(errors))


def load_registry(path: Path = REGISTRY_PATH) -> dict[str, Any]:
    try:
        data: object = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError) as exc:
        raise RegistryError(
            f"cannot load model pricing registry {path}: {exc}"
        ) from exc
    validation = validate_registry(data)
    validation.raise_for_errors()
    return cast(dict[str, Any], data)


LITELLM_URL = (
    "https://raw.githubusercontent.com/BerriAI/litellm/"
    "main/model_prices_and_context_window.json"
)
PRICE_FIELDS = {
    "input": "input_cost_per_token",
    "output": "output_cost_per_token",
    "cached_input": "cache_read_input_token_cost",
    "cache_write_5m": "cache_creation_input_token_cost",
}
SNAPSHOT_SUFFIX_RE = re.compile(
    r"(?:(?:preview|beta)-)?(?:\d{4}|\d{8}|\d{4}-\d{2}-\d{2}|\d{2}-\d{2}|\d{2}-\d{4})"
)
SPECIALIZED_MODEL_PARTS = {
    "audio",
    "deep-research",
    "embedding",
    "embeddings",
    "image",
    "live",
    "omni",
    "realtime",
    "robotics",
    "search",
    "speech",
    "transcribe",
    "transcription",
    "tts",
    "video",
    "vision",
}
MEDIA_OUTPUT_FIELDS = {
    "output_cost_per_audio_token",
    "output_cost_per_image",
    "output_cost_per_video_token",
}
XAI_MODEL_MARKER = '{"$typeName":"auth_mgmt.LanguageModel"'
XAI_PUBLIC_MODELS_MARKER = "globalThis.__XAI_PUBLIC_MODELS__="
XAI_PRICING_FIELDS = {
    "batchDiscountPercent",
    "cachedPromptTokenPrice",
    "cachedPromptTokenPriceLongContext",
    "completionTextTokenPrice",
    "completionTokenPriceLongContext",
    "longContextThreshold",
    "promptImageTokenPrice",
    "promptTextTokenPrice",
    "promptTextTokenPriceLongContext",
    "searchPrice",
}


@dataclass(frozen=True)
class AuditResult:
    source_changes: tuple[str, ...] = ()
    price_conflicts: tuple[str, ...] = ()
    missing_models: tuple[str, ...] = ()
    unverifiable_prices: tuple[str, ...] = ()
    discovered_models: tuple[str, ...] = ()

    @property
    def has_findings(self) -> bool:
        return bool(self.source_changes or self.price_conflicts)


class _VisibleTextParser(HTMLParser):
    def __init__(self) -> None:
        super().__init__(convert_charrefs=True)
        self._ignored_depth = 0
        self.parts: list[str] = []

    def handle_starttag(self, tag: str, attrs: list[tuple[str, str | None]]) -> None:
        if tag in {"script", "style", "svg", "noscript"}:
            self._ignored_depth += 1

    def handle_endtag(self, tag: str) -> None:
        if tag in {"script", "style", "svg", "noscript"} and self._ignored_depth:
            self._ignored_depth -= 1

    def handle_data(self, data: str) -> None:
        if not self._ignored_depth:
            self.parts.append(data)


def _annotation(kind: str, message: str) -> None:
    if os.environ.get("GITHUB_ACTIONS"):
        print(f"::{kind} title=Model pricing registry::{message}")
    else:
        print(f"{kind.upper()}: {message}")


def _fetch(url: str, timeout: float) -> bytes:
    request = urllib.request.Request(
        url,
        headers={
            "Accept": "application/json,text/html;q=0.9,*/*;q=0.8",
            "User-Agent": "mark-model-pricing-audit/1",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            return response.read()
    except (OSError, urllib.error.URLError) as exc:
        raise RuntimeError(f"cannot fetch {url}: {exc}") from exc


def _visible_text(text: str) -> str:
    parser = _VisibleTextParser()
    parser.feed(text)
    return " ".join(parser.parts)


def _normalise_source_text(text: str) -> str:
    return " ".join(html.unescape(text).split())


def _xai_public_pricing_records(section: str, source_name: str) -> str:
    """Read the public JSON assignment as data, never execute provider scripts.

    Media-only/empty clusters are valid. Identical language records are repeated
    across regions: deduplicate those while retaining any differing tariffs.
    """
    try:
        payload = section.split(XAI_PUBLIC_MODELS_MARKER, 1)[1].strip()
        data, end = json.JSONDecoder().raw_decode(payload)
        if payload[end:].strip() not in ("", ";"):
            raise ValueError("unexpected content after public model JSON")
        if not isinstance(data, dict) or not isinstance(
            data.get("clusterConfigs"), list
        ):
            raise ValueError("missing clusterConfigs list")
        records: set[str] = set()
        for cluster in data["clusterConfigs"]:
            if not isinstance(cluster, dict):
                raise ValueError("invalid cluster")
            models = cluster.get("languageModels", [])
            if not isinstance(models, list):
                raise ValueError("invalid languageModels list")
            for model in models:
                if (
                    not isinstance(model, dict)
                    or not isinstance(model.get("name"), str)
                    or not model["name"]
                ):
                    raise ValueError("unnamed language model")
                if (
                    not {
                        "promptTextTokenPrice",
                        "completionTextTokenPrice",
                        "cachedPromptTokenPrice",
                    }
                    <= model.keys()
                ):
                    raise ValueError(f"incomplete prices for {model['name']!r}")
                record: dict[str, Any] = {"name": model["name"]}
                for key in sorted(XAI_PRICING_FIELDS & model.keys()):
                    value = model[key]
                    if isinstance(value, bool) or not isinstance(
                        value, (str, int, float)
                    ):
                        raise ValueError(f"invalid {key} for {model['name']!r}")
                    number = float(value)
                    if not 0 <= number < float("inf"):
                        raise ValueError(f"invalid {key} for {model['name']!r}")
                    record[key] = str(value)
                aliases = model.get("aliases", [])
                if not isinstance(aliases, list) or not all(
                    isinstance(alias, str) and alias for alias in aliases
                ):
                    raise ValueError(f"invalid aliases for {model['name']!r}")
                record["aliases"] = sorted(set(aliases))
                records.add(json.dumps(record, sort_keys=True, separators=(",", ":")))
        if not records:
            raise ValueError("no language models")
        return "[" + ",".join(sorted(records)) + "]"
    except (ValueError, IndexError, OverflowError) as exc:
        raise RuntimeError(
            f"{source_name} pricing source has invalid public model data: {exc}"
        ) from exc


def _xai_pricing_records(section: str, source_name: str) -> str:
    if XAI_PUBLIC_MODELS_MARKER in section:
        return _xai_public_pricing_records(section, source_name)
    # Retain support for the older RSC payload and its offline audit fixtures.
    decoded = section.replace('\\"', '"')
    records: list[dict[str, str]] = []
    for chunk in decoded.split(XAI_MODEL_MARKER)[1:]:
        name_match = re.search(r'"name":"([^"\\]+)"', chunk)
        if name_match is None:
            raise RuntimeError(f"{source_name} pricing source has an unnamed model")
        record = {"name": name_match.group(1)}
        for field, quoted, bare in re.findall(
            r'"([A-Za-z][A-Za-z0-9]+)":(?:"([^"\\]+)"|([^,}]+))', chunk
        ):
            if field in XAI_PRICING_FIELDS:
                record[field] = quoted or bare
        if not {"promptTextTokenPrice", "completionTextTokenPrice"} <= record.keys():
            raise RuntimeError(
                f"{source_name} pricing source has incomplete prices for "
                f"{record['name']!r}"
            )
        records.append(record)
    if not records:
        raise RuntimeError(f"{source_name} pricing source has no language models")
    records.sort(key=lambda record: record["name"])
    return json.dumps(records, sort_keys=True, separators=(",", ":"))


def _source_section(
    content: bytes,
    provider: dict[str, Any] | None = None,
    *,
    source_name: str = "source",
) -> str:
    text = content.decode("utf-8", errors="replace")
    if provider is None:
        prefix = text[:1000].lower()
        if "<html" in prefix or "<!doctype" in prefix:
            text = _visible_text(text)
        return _normalise_source_text(text)

    source_format = provider["audit_format"]
    if source_format == "visible":
        text = _visible_text(text)
    elif (
        source_format == "embedded"
        and provider["audit_start"] != XAI_PUBLIC_MODELS_MARKER
    ):
        # HTML entities are not decoded inside raw script contents. Preserve
        # the JSON assignment exactly rather than repairing malformed prices.
        text = html.unescape(text)

    start_marker = provider["audit_start"]
    start = text.find(start_marker)
    if start < 0:
        raise RuntimeError(
            f"{source_name} pricing source is missing start marker {start_marker!r}"
        )
    end_marker = provider.get("audit_end")
    end = len(text)
    if end_marker:
        end = text.find(end_marker, start + len(start_marker))
        if end < 0:
            raise RuntimeError(
                f"{source_name} pricing source is missing end marker {end_marker!r}"
            )
    section = text[start:end]
    missing = [
        marker for marker in provider["required_markers"] if marker not in section
    ]
    if missing:
        markers = ", ".join(repr(marker) for marker in missing)
        raise RuntimeError(
            f"{source_name} pricing source is missing required marker(s): {markers}"
        )
    if source_format == "embedded":
        return _xai_pricing_records(section, source_name)
    return _normalise_source_text(section)


def _source_hash(
    content: bytes,
    provider: dict[str, Any] | None = None,
    *,
    source_name: str = "source",
) -> str:
    section = _source_section(content, provider, source_name=source_name)
    return hashlib.sha256(section.encode("utf-8")).hexdigest()


def _upstream_short_name(key: str) -> str:
    return key.rsplit("/", 1)[-1]


def _upstream_index(data: object) -> dict[str, list[tuple[str, dict[str, Any]]]]:
    if not isinstance(data, dict):
        raise RuntimeError("LiteLLM model map must be an object")
    index: dict[str, list[tuple[str, dict[str, Any]]]] = {}
    for raw_key, raw_value in data.items():
        if not isinstance(raw_key, str) or not isinstance(raw_value, dict):
            continue
        value = cast(dict[str, Any], raw_value)
        provider = value.get("litellm_provider")
        if not isinstance(provider, str):
            continue
        index.setdefault(provider, []).append((raw_key, value))
    return index


def _tracked_names(name: str, spec: dict[str, Any]) -> set[str]:
    return {
        normalise_model_name(candidate)
        for candidate in (name, *spec.get("aliases", []))
    }


def _find_upstream_model(
    candidates: list[tuple[str, dict[str, Any]]], names: set[str]
) -> tuple[str, dict[str, Any]] | None:
    matches = [
        candidate
        for candidate in candidates
        if _covered_by_known_name(
            normalise_model_name(_upstream_short_name(candidate[0])), names
        )
    ]
    if not matches:
        return None
    matches.sort(key=lambda item: ("/" in item[0], len(item[0]), item[0]))
    return matches[0]


def _usd_per_million(value: object) -> float | None:
    if isinstance(value, bool) or not isinstance(value, (int, float)):
        return None
    return float(value) * 1_000_000


def _same_price(left: float, right: float) -> bool:
    return abs(left - right) <= max(1e-9, abs(left) * 1e-9)


def _covered_by_known_name(candidate: str, known: set[str]) -> bool:
    if candidate in known:
        return True
    for name in known:
        if not candidate.startswith(f"{name}-"):
            continue
        suffix = candidate[len(name) + 1 :]
        if suffix in {"latest", "preview", "beta"} or SNAPSHOT_SUFFIX_RE.fullmatch(
            suffix
        ):
            return True
    return False


def _matches_discovery_prefix(candidate: str, prefix: str) -> bool:
    normalised = normalise_model_name(prefix)
    if normalised.endswith("-"):
        return candidate.startswith(normalised)
    return candidate == normalised or candidate.startswith(f"{normalised}-")


def _has_specialized_name(name: str) -> bool:
    padded = f"-{name}-"
    return any(f"-{part}-" in padded for part in SPECIALIZED_MODEL_PARTS)


def _is_text_model_candidate(name: str, spec: dict[str, Any]) -> bool:
    if _has_specialized_name(name):
        return False
    input_modalities = spec.get("supported_modalities")
    if isinstance(input_modalities, list) and "text" not in input_modalities:
        return False
    output_modalities = spec.get("supported_output_modalities")
    if isinstance(output_modalities, list) and set(output_modalities) != {"text"}:
        return False
    if spec.get("supports_audio_output") is True:
        return False
    return not any(spec.get(field) is not None for field in MEDIA_OUTPUT_FIELDS)


def _audit_litellm(
    registry: dict[str, Any], upstream: object
) -> tuple[list[str], list[str], list[str], list[str]]:
    index = _upstream_index(upstream)
    conflicts: list[str] = []
    missing: list[str] = []
    unverifiable: list[str] = []
    discovered: list[str] = []
    known_by_provider: dict[str, set[str]] = {}

    for name, raw_spec in registry["models"].items():
        spec = cast(dict[str, Any], raw_spec)
        provider_name = spec["provider"]
        provider = registry["providers"][provider_name]
        upstream_provider = provider.get("litellm_provider")
        names = _tracked_names(name, spec)
        if isinstance(upstream_provider, str):
            known_by_provider.setdefault(upstream_provider, set()).update(names)
        if (
            not isinstance(upstream_provider, str)
            or spec.get("audit", True) is False
            or spec["status"] != "active"
        ):
            continue
        found = _find_upstream_model(index.get(upstream_provider, []), names)
        if found is None:
            missing.append(
                f"`{name}` was not found in LiteLLM provider `{upstream_provider}`"
            )
            continue
        upstream_key, upstream_spec = found
        ignored = set(spec.get("litellm_ignore_fields", []))
        for local_field, upstream_field in PRICE_FIELDS.items():
            if local_field in ignored or local_field not in spec["pricing"]:
                continue
            upstream_price = _usd_per_million(upstream_spec.get(upstream_field))
            if upstream_price is None:
                unverifiable.append(
                    f"`{name}` `{local_field}` is unverifiable because LiteLLM "
                    f"`{upstream_key}` omits `{upstream_field}`"
                )
                continue
            local_price = float(spec["pricing"][local_field])
            if not _same_price(local_price, upstream_price):
                conflicts.append(
                    f"`{name}` `{local_field}` is ${local_price:g}/M; "
                    f"LiteLLM `{upstream_key}` reports ${upstream_price:g}/M"
                )

    for provider_name, provider in registry["providers"].items():
        upstream_provider = provider.get("litellm_provider")
        prefixes = provider.get("discovery_prefixes", [])
        if not isinstance(upstream_provider, str) or not prefixes:
            continue
        known = known_by_provider.get(upstream_provider, set())
        seen: set[str] = set()
        for upstream_key, spec in index.get(upstream_provider, []):
            mode = spec.get("mode")
            if mode not in (None, "chat", "completion", "responses"):
                continue
            short_name = _upstream_short_name(upstream_key)
            normalised = normalise_model_name(short_name)
            if (
                normalised in seen
                or _covered_by_known_name(normalised, known)
                or not _is_text_model_candidate(normalised, spec)
            ):
                continue
            if not any(
                _matches_discovery_prefix(normalised, prefix) for prefix in prefixes
            ):
                continue
            seen.add(normalised)
            discovered.append(
                f"`{short_name}` appears in LiteLLM provider `{upstream_provider}` "
                f"but is not in the registry ({provider_name})"
            )

    return (
        sorted(conflicts),
        sorted(missing),
        sorted(unverifiable),
        sorted(discovered),
    )


def audit_registry(
    registry: dict[str, Any], *, timeout: float, litellm_url: str
) -> AuditResult:
    source_changes: list[str] = []
    for name, provider in registry["providers"].items():
        official_url = provider.get("official_pricing_url")
        if not official_url:
            continue
        audit_url = provider["audit_url"]
        expected = provider.get("pricing_page_sha256")
        actual = _source_hash(_fetch(audit_url, timeout), provider, source_name=name)
        if expected != actual:
            source_changes.append(
                f"[{name}]({official_url}) changed "
                f"(`{expected or 'snapshot missing'}` -> `{actual}`)"
            )

    upstream = json.loads(_fetch(litellm_url, timeout))
    conflicts, missing, unverifiable, discovered = _audit_litellm(registry, upstream)
    return AuditResult(
        tuple(sorted(source_changes)),
        tuple(conflicts),
        tuple(missing),
        tuple(unverifiable),
        tuple(discovered),
    )


def _report_section(title: str, items: tuple[str, ...]) -> list[str]:
    lines = [f"## {title}", ""]
    if items:
        lines.extend(f"- {item}" for item in items)
    else:
        lines.append("None.")
    lines.append("")
    return lines


def render_report(registry: dict[str, Any], result: AuditResult) -> str:
    lines = [
        "# Model Pricing Audit",
        "",
        f"Registry revision: `{registry['revision']}`  ",
        f"Last verified: `{registry['verified_at']}`",
        "",
        "This is a review queue, not an automatic price update. Verify every "
        "change against the linked official provider page before editing the registry.",
        "",
    ]
    lines.extend(_report_section("Official Source Changes", result.source_changes))
    lines.extend(_report_section("Price Conflicts", result.price_conflicts))
    lines.extend(
        _report_section("Tracked Models Missing Upstream", result.missing_models)
    )
    lines.extend(
        _report_section("Unverifiable Tracked Prices", result.unverifiable_prices)
    )
    lines.extend(_report_section("New Model Candidates", result.discovered_models))
    return "\n".join(lines).rstrip() + "\n"


def _write_registry(path: Path, registry: dict[str, Any]) -> None:
    path.write_text(
        json.dumps(registry, indent=2, sort_keys=False) + "\n", encoding="utf-8"
    )


def accept_source_snapshots(
    path: Path, registry: dict[str, Any], *, timeout: float, verified_at: date
) -> None:
    for name, provider in registry["providers"].items():
        if provider.get("official_pricing_url"):
            audit_url = provider["audit_url"]
            provider["pricing_page_sha256"] = _source_hash(
                _fetch(audit_url, timeout), provider, source_name=name
            )
    registry["verified_at"] = verified_at.isoformat()
    _write_registry(path, registry)


def _parse_date(value: str) -> date:
    try:
        return date.fromisoformat(value)
    except ValueError as exc:
        raise argparse.ArgumentTypeError("expected YYYY-MM-DD") from exc


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Validate and audit Mark's checked-in model pricing registry."
    )
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--check", action="store_true", help="validate local data")
    mode.add_argument(
        "--audit", action="store_true", help="compare sources and LiteLLM"
    )
    mode.add_argument(
        "--accept-source-snapshots",
        action="store_true",
        help="record current official-page hashes after manual verification",
    )
    parser.add_argument("--registry", type=Path, default=REGISTRY_PATH)
    parser.add_argument("--report", type=Path)
    parser.add_argument("--today", type=_parse_date, default=date.today())
    parser.add_argument("--verified-at", type=_parse_date)
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--litellm-url", default=LITELLM_URL)
    args = parser.parse_args()

    try:
        registry = load_registry(args.registry)
    except RegistryError as exc:
        _annotation("error", str(exc))
        return 1

    validation = validate_registry(registry, today=args.today, enforce_freshness=True)
    for warning in validation.warnings:
        _annotation("warning", warning)
    for error in validation.errors:
        _annotation("error", error)
    if validation.errors:
        return 1

    if args.accept_source_snapshots:
        if args.verified_at is None:
            _annotation("error", "--verified-at is required when accepting snapshots")
            return 1
        try:
            accept_source_snapshots(
                args.registry,
                registry,
                timeout=args.timeout,
                verified_at=args.verified_at,
            )
        except RuntimeError as exc:
            _annotation("error", str(exc))
            return 1
        print(f"Updated official source snapshots in {args.registry}")
        return 0

    if not args.audit:
        print(
            f"Registry {registry['revision']} is valid "
            f"({len(registry['models'])} models, verified {registry['verified_at']})"
        )
        return 0

    try:
        result = audit_registry(
            registry, timeout=args.timeout, litellm_url=args.litellm_url
        )
    except (RuntimeError, ValueError, json.JSONDecodeError) as exc:
        _annotation("error", str(exc))
        return 1
    report = render_report(registry, result)
    if args.report:
        args.report.parent.mkdir(parents=True, exist_ok=True)
        args.report.write_text(report, encoding="utf-8")
    print(report, end="")
    return 2 if result.has_findings else 0


if __name__ == "__main__":
    raise SystemExit(main())
