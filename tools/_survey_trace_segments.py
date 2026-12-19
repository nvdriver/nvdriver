"""Dependency-free helpers for check_gpu_engine_live_binary.py's trace comparison.

Kept separate so the offline tests can import them without unicorn or the stock object.
"""
import hashlib
import os
import tempfile

COMBINED_SEGMENT_MARKS = ("/", ",")
# Labels that name one callback but say the envelope runs on into others, e.g. segment 74
# "KernelBus PostLoad and following engines" in map_trace_segments.py.
COMBINED_SEGMENT_PHRASES = ("and following", "and other")

# Exact ranges observed in the live callback harness. These are narrower than some map
# segments; a map segment that crosses one of these bounds is not an execution-window match.
CALLBACK_WINDOWS = {
    (0xcc4c31, "PreInitLocked"): (37591, 37603),  # OBJBUS; includes KernelGmmu callee reads
    (0xdb32a1, "PreInitLocked"): (37713, 37722),  # OBJACR
    (0x9aad0e, "InitLocked"): (48161, 48181),     # OBJMC; includes slot 0x1b0 callee
    (0x9ddede, "InitLocked"): (48182, 48184),     # OBJTMR
    (0xcc4c31, "InitLocked"): (107714, 107727),   # OBJBUS fuse reads
    (0x9aad0e, "Load"): (139243, 139246),         # OBJMC
    (0x3827ff, "Load"): (139247, 139248),         # KernelMc
    (0x9ddede, "Load"): (139250, 139259),         # OBJTMR
    (0xcc4c31, "Load"): (140573, 140587),         # OBJBUS
}
CALLBACK_CLASS_NAMES = {
    0xcc4c31: "OBJBUS", 0xdb32a1: "OBJACR", 0x9aad0e: "OBJMC",
    0x9ddede: "OBJTMR", 0x3827ff: "KernelMc",
}
CALLBACK_CLASS_IDS = {name: number for number, name in CALLBACK_CLASS_NAMES.items()}


def _is_combined(engine):
    lowered = engine.lower()
    return (any(mark in engine for mark in COMBINED_SEGMENT_MARKS)
            or " + " in engine
            or any(phrase in lowered for phrase in COMBINED_SEGMENT_PHRASES))


def transcript_matches_digest(data, expected):
    return hashlib.sha256(data).hexdigest() == expected


def attribute_trace_segments(segments, stage, class_name, slot, windows=CALLBACK_WINDOWS,
                             class_id=None, class_names=CALLBACK_CLASS_NAMES):
    """Classify map candidates without promoting a segment boundary to an execution fact."""
    if class_id is None:
        class_id = next((number for number, name in class_names.items()
                         if name.lower() == class_name.lower()), None)
    window_key = (class_id, slot)
    window = windows.get(window_key)
    candidates = []
    for segment in segments:
        segment_stage = segment.get("stage", "").lower().startswith((stage or "").lower())
        label = segment.get("engine", "")
        label_class_match = bool(class_name and class_name.lower() in label.lower())
        label_match = (segment_stage and slot and label_class_match
                       and slot.lower() in label.lower())
        first, last = segment["first_line"], segment["last_line"]
        window_overlap = window and first <= window[1] and window[0] <= last
        if not window_overlap and not (segment_stage and label_class_match):
            continue
        window_match = bool(window_overlap and first >= window[0] and last <= window[1])
        other_windows = [key for key, span in windows.items()
                         if key != window_key
                         and first <= span[1] and span[0] <= last]
        if other_windows or (window_overlap and not window_match):
            attribution = "conflict"
        elif window_match:
            attribution = "execution_window"
        else:
            attribution = "label_only"
        label_relation = ("callback_label" if label_match else
                          "class_label_only" if segment_stage and label_class_match else
                          "other_or_unresolved_label")
        item = {"segment": segment["id"], "label": segment.get("engine", ""),
                "attribution": attribution,
                "map_label_relation": label_relation}
        if other_windows:
            item["overlapping_execution_windows"] = [
                {"class": class_names.get(key[0], key[0]),
                 "slot": key[1], "lines": list(windows[key])}
                for key in other_windows]
        candidates.append(item)
    return candidates


def target_not_dispatched_fields(result, last_callback, target_slot):
    """Keep the last returned callback distinct from a callback interrupted in flight."""
    result["stopped"] = "target callback was not dispatched in the three stock passes"
    if last_callback is not None and last_callback["slot"] != target_slot:
        result["last_callback"] = last_callback
    return result


def survey_stop_fields(result, target_records, pass_stop, last_callback, target_slot):
    """Finalize returned, undispatched, and stopped survey paths without inventing a cause."""
    completed = bool(target_records) and all(record.get("status") is not None
                                             for record in target_records)
    result["completed"] = completed
    if not target_records and "stopped" not in result:
        if pass_stop:
            result["stopped"] = pass_stop
            if last_callback is not None and last_callback["slot"] != target_slot:
                result["last_callback"] = last_callback
        else:
            target_not_dispatched_fields(result, last_callback, target_slot)
    elif not completed and "stopped" not in result:
        result["stopped"] = "target callback did not return a status"
    return result


def incomplete_worker_result(class_id, slot, state, stopped):
    """Represent a worker that returned no SURVEY record as incomplete with unknown context."""
    return {"class_id": f"{class_id:x}", "slot": slot, "completed": False,
            "incomplete": True,
            "mode": "context", "worker_result_state": state,
            "context_state": "not_returned", "earlier_callbacks_context": None,
            "transcript_identity_verified": False, "stopped": stopped}


def prepare_trace_comparison(segments, stage, class_name, slot, class_id,
                             windows=CALLBACK_WINDOWS, class_names=CALLBACK_CLASS_NAMES):
    """Production selection stage: only wholly contained live windows feed comparisons."""
    attributions = attribute_trace_segments(segments, stage, class_name, slot,
                                            windows, class_id, class_names)
    matches = comparison_segments(segments, attributions)
    _single, ambiguous = select_trace_segments(matches, stage, class_name, slot)
    ambiguous_ids = {segment["id"] for segment in ambiguous}
    return {"segments": [segment for segment in matches
                         if segment["id"] not in ambiguous_ids],
            "ambiguous": ambiguous, "segment_attribution": attributions}


def comparison_segments(segments, attributions):
    """Return only segments whose complete range fits an observed callback window."""
    allowed = {item["segment"] for item in attributions
               if item["attribution"] == "execution_window"}
    return [segment for segment in segments if segment["id"] in allowed]


def row_is_trace_backed(entry, comparison):
    """Require a complete, identity-verified worker and execution-window evidence."""
    reads = entry.get("read_provenance_counts", {})
    writes_compared = comparison.get("writes_classification") not in (
        None, "no_matching_segment")
    return bool(entry.get("completed")
                and entry.get("transcript_identity_verified")
                and entry.get("incomplete") is False
                and entry.get("reads", 0) + entry.get("writes", 0)
                and reads.get("transcript", 0) + reads.get("transcript-fallback", 0) > 0
                and reads.get("fixture", 0) == 0
                and reads.get("other", 0) == 0
                and writes_compared
                and comparison.get("classification") != "transcript_mismatch"
                and not comparison.get("excluded_ambiguous_segments")
                and comparison.get("segments")
                and all(item["attribution"] == "execution_window"
                        for item in comparison.get("segment_attribution", [])))


def transcript_snapshot(path):
    """Copy selected input once and return a read-only inherited fd plus its identity."""
    source = path.read_bytes()
    snapshot = tempfile.TemporaryFile()
    snapshot.write(source)
    snapshot.flush()
    snapshot.seek(0)
    fd = os.open(f"/proc/self/fd/{snapshot.fileno()}", os.O_RDONLY)
    return snapshot, fd, hashlib.sha256(source).hexdigest()


def select_trace_segments(segments, stage, class_name, slot):
    """Split class-and-stage matches into single-callback segments and ambiguous combined ones."""
    matches = [segment for segment in segments
               if stage and class_name
               and segment.get("stage", "").lower().startswith(stage.lower())
               and slot.lower() in segment.get("engine", "").lower()
               and class_name.lower() in segment.get("engine", "").lower()]
    combined = [segment for segment in matches if _is_combined(segment.get("engine", ""))]
    ambiguous = combined
    single = [segment for segment in matches if segment not in ambiguous]
    return single, ambiguous
