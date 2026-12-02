"""Host-side THREAD-04 checks for a single disposable crash arm.

The admitted host owns the debugger transport, request submission, store and
peer. This module makes no subprocesses, network calls, or signals on import.
The transport must enforce the absolute deadlines, including cleanup if a
launch has an uncertain outcome. Observations contain redacted identities only.
"""

from __future__ import annotations

from dataclasses import dataclass
import hashlib
import math
from pathlib import Path
import re
import signal
import time
from typing import Protocol
from urllib.parse import quote


# Source locations are starting points for candidate line-table resolution.
# The adopted binding must name the exact compiled symbol and module address.
ANCHORS = {
    "before_acceptance_commit": (
        "src/uar/api/a2a/thread_service.rs", 689,
        "send_internal", "None => store.create_a2a_binding(&record).await,",
    ),
    "after_acceptance_before_enqueue": (
        "src/uar/runtime/actor/system.rs", 186,
        "ActorHandle::submit_authorized_prompt_with_client_tools", ".send_message(AgentMessage::UserRun {",
    ),
    "after_enqueue_before_claim": (
        "src/uar/runtime/actor/agent_actor.rs", 138,
        "AgentActor", "Ok(()) => session.execute_named_with_client_tools(",
    ),
    "after_claim_before_effect": (
        "src/uar/runtime/thread/actor_host.rs", 463,
        "execute_request", "let root = ActorRootBinding {",
    ),
    "after_effect_before_receipt": (
        "src/llm/orchestrator.rs", 2557,
        "preserve_canonical_tool_result", "let stored = store.save_canonical_tool_receipt(&receipt).await?;",
    ),
    "after_receipt_before_publication": (
        "src/llm/orchestrator.rs", 1707,
        "execute_direct_tool", "let canonical = serde_json::to_string(&value)?;",
    ),
}

ROWS = {"linux/surreal/crash", "linux/postgres/crash", "macos/surreal/crash", "macos/postgres/crash"}


class Blocked(RuntimeError):
    """The fixture, authority, or observation has not been established."""


class NotExercised(Blocked):
    """The observed stop did not establish the exact requested cut."""


class Failed(RuntimeError):
    """An exercised replay contradicted a required product outcome."""


def require(condition: bool, message: str) -> None:
    if not condition:
        raise Blocked(message)


def remaining(deadline: float) -> float:
    seconds = deadline - time.monotonic()
    require(math.isfinite(seconds) and seconds > 0, "THREAD-04 operation deadline exhausted")
    return seconds


def sha256(value: object) -> bool:
    return isinstance(value, str) and bool(re.fullmatch(r"[0-9a-f]{64}", value))


@dataclass(frozen=True)
class FrozenFile:
    path: Path
    sha256: str

    def verify(self, deadline: float) -> None:
        try:
            require(self.path.is_absolute() and self.path.resolve(strict=True) == self.path
                    and self.path.is_file() and sha256(self.sha256), "frozen file binding is invalid")
            digest = hashlib.sha256()
            with self.path.open("rb") as stream:
                while True:
                    remaining(deadline)
                    block = stream.read(1024 * 1024)
                    if not block:
                        break
                    digest.update(block)
        except OSError as error:
            raise Blocked("frozen file could not be read") from error
        require(digest.hexdigest() == self.sha256, "frozen file digest differs")


@dataclass(frozen=True)
class Breakpoint:
    source: FrozenFile
    line: int
    symbol: str
    module_id: str
    file_address: int


@dataclass(frozen=True)
class Binding:
    row: str
    cut_id: str
    source_root: Path
    debugger_kind: str
    debugger: FrozenFile
    binary: FrozenFile
    config: FrozenFile
    symbols: tuple[FrozenFile, ...]
    breakpoint: Breakpoint

    def verify(self, deadline: float) -> None:
        require(self.row in ROWS and self.cut_id in ANCHORS, "unknown THREAD-04 row or cut")
        kind = "lldb" if self.row.startswith("macos/") else "gdb"
        require(self.debugger_kind == kind and self.symbols, "admitted debugger and debug files are required")
        require(self.binary.path.name == "universal-agent-runtime", "standalone UAR candidate is required")
        source, line, function, statement = ANCHORS[self.cut_id]
        bp = self.breakpoint
        require(bp.source.path == self.source_root / source and bp.line == line
                and function in bp.symbol and bp.module_id and bp.file_address > 0,
                "breakpoint differs from the frozen production source anchor")
        for item in (self.debugger, self.binary, self.config, bp.source, *self.symbols):
            item.verify(deadline)
        with bp.source.path.open(encoding="utf-8") as stream:
            for number, text in enumerate(stream, 1):
                if number == bp.line:
                    remaining(deadline)
                    if statement in text:
                        return
                    break
        raise Blocked("frozen production statement differs at the bound line")


@dataclass(frozen=True)
class Scope:
    invocation_id: str
    process_scope: str
    store_instance: str
    persistent_state: str
    database: str
    provider_peer: str
    tool_peer: str
    journal: str
    identity_endpoint: str
    owner_id: str
    owner_key: str
    tenant: str
    agent: str
    message_id: str
    # Digest over the actual outgoing logical v1 entry and body, excluding the
    # JSON-RPC envelope ID. This is separate from the server's reservation digest.
    logical_request_sha256: str
    expected_result_sha256: str

    def task_id(self) -> str:
        # A2aBinding::storage_key_for measures UTF-8 byte lengths.
        parts = (self.owner_key, self.agent, self.message_id)
        encoded = "".join(f"{len(part.encode('utf-8'))}:{part}" for part in parts)
        return "a2a-" + hashlib.sha256(encoded.encode("utf-8")).hexdigest()


@dataclass(frozen=True)
class ProcessIdentity:
    scope: str
    pid: int
    start_identity: str
    executable: FrozenFile

    def validate(self, process_scope: str, executable: FrozenFile) -> None:
        require(self.scope == process_scope and type(self.pid) is int and self.pid > 1
                and self.start_identity and self.executable == executable,
                "missing exact owned process identity")


@dataclass(frozen=True)
class Running:
    scope: Scope
    candidate: ProcessIdentity
    config_sha256: str
    runtime_epoch: str
    readiness_receipt_sha256: str


@dataclass(frozen=True)
class Launched:
    runtime: Running
    debugger: ProcessIdentity
    breakpoint: Breakpoint
    session_id: str
    # Separate kernel-observed launch lineage. LLDB can use an owned debugserver.
    parent_chain: tuple[ProcessIdentity, ...]
    ownership_receipt_sha256: str


@dataclass(frozen=True)
class Stopped:
    launch: Launched
    breakpoint: Breakpoint
    stop_id: str
    reason: str
    all_stopped: bool
    trigger_receipt_sha256: str
    debugger_receipt_sha256: str
    ownership_receipt_sha256: str


@dataclass(frozen=True)
class DurableRecord:
    id: str
    run_id: str
    digest: str


@dataclass(frozen=True)
class DurableRoot(DurableRecord):
    completed_result_sha256: str | None


@dataclass(frozen=True)
class McpReceipt:
    run_id: str
    call_id: str
    sequence: int
    result_sha256: str
    completeness: str
    outcome: str


@dataclass(frozen=True)
class Reservation:
    task_id: str
    run_id: str
    request_digest: str
    runtime_epoch: str
    dispatch_state: str
    projected_terminal: bool


@dataclass(frozen=True)
class Snapshot:
    scope: Scope
    trigger_receipt_sha256: str
    # Observers independently select the scoped original reservation, its roots,
    # and canonical MCP receipts. Tuples retain duplicates for the comparator.
    reservations: tuple[Reservation, ...]
    roots: tuple[DurableRoot, ...]
    canonical_mcp: tuple[McpReceipt, ...]
    provider_submissions: int
    tool_invocations: int
    effects: int
    store_receipt_sha256: str
    provider_receipt_sha256: str
    tool_journal_sha256: str


@dataclass(frozen=True)
class Terminal:
    candidate: ProcessIdentity
    debugger: ProcessIdentity
    stop_id: str
    exit_signal: int
    inferior_reaped: bool
    debugger_returncode: int
    ownership_receipt_sha256: str
    debugger_receipt_sha256: str


@dataclass(frozen=True)
class AbortSettlement:
    scope: Scope
    candidate: ProcessIdentity | None
    debugger: ProcessIdentity | None
    owned_processes_settled: bool
    ownership_receipt_sha256: str


class DebuggerTransport(Protocol):
    """Owned host adapter for the admitted LLDB or GDB, in the row's PID scope.

    Launch the exact binary with only `--config` and the exact frozen config
    path as runtime argv. Register both process handles before reporting ready.
    Resolve one address in the candidate module before continuing the inferior.
    Control only a session launched by this adapter. At kill use the debugger's
    exact stopped inferior handle, revalidate it atomically, and reap both
    processes. Persist independent OS identity receipts and each raw debugger
    observation outside the behavior worker, including timeout and abort paths.
    Join the breakpoint to the initial request using a raw stop witness or
    exclusive owned ingress that proves no competing request could hit it.
    """

    def launch_owned(self, binding: Binding, scope: Scope, deadline: float) -> Launched: ...

    def observe_stop(self, launch: Launched, trigger: SendObservation, deadline: float) -> Stopped: ...

    def kill_owned_stopped_inferior(self, stop: Stopped, deadline: float) -> Terminal: ...

    def settle_aborted_launch(self, scope: Scope, hard_stop_issued: bool, deadline: float) -> AbortSettlement:
        """Use only the original owned handles. Never repeat an issued kill."""
        ...


class IndependentObserver(Protocol):
    """Read owned database rows and retained peer journals independently of UAR.

    Bind the database instance and persistent state independently of the UAR
    config. Select the original owner, tenant, agent and logical request.
    Preserve all matching rows, request and effect counts. Count tool calls
    at ingress even if the peer deduplicates the durable effect. The store
    read selects the canonical governed MCP receipt for this effect and
    includes its retained value digest. Make absence observations against
    the case's original scope even where the binding does not exist yet.
    """

    def snapshot(self, trigger: SendObservation, deadline: float) -> Snapshot: ...


@dataclass(frozen=True)
class SendObservation:
    scope: Scope
    runtime_epoch: str
    path: str
    version: str
    method: str
    message_id: str
    role: str
    text_parts: int
    has_task_id: bool
    return_immediately: bool
    submissions: int
    logical_request_sha256: str
    request_receipt_sha256: str


def check_send(send: SendObservation, runtime: Running) -> None:
    scope = runtime.scope
    require(send.scope == scope and send.runtime_epoch == runtime.runtime_epoch
            and send.path == f"/a2a/v1/agents/{quote(scope.agent, safe='')}"
            and send.version == "1.0" and send.method == "SendMessage"
            and send.message_id == scope.message_id and send.role == "ROLE_USER"
            and type(send.text_parts) is int and send.text_parts == 1
            and send.has_task_id is False and send.return_immediately is True
            and type(send.submissions) is int and send.submissions == 1
            and send.logical_request_sha256 == scope.logical_request_sha256
            and sha256(send.request_receipt_sha256),
            "exact single initial-form A2A v1 request was not observed")


def check_snapshot(snapshot: Snapshot, trigger: SendObservation) -> None:
    scope = trigger.scope
    require(snapshot.scope == scope and snapshot.trigger_receipt_sha256 == trigger.request_receipt_sha256
            and all(sha256(value) for value in (snapshot.store_receipt_sha256,
                snapshot.provider_receipt_sha256, snapshot.tool_journal_sha256))
            and all(type(value) is int and value >= 0 for value in
                (snapshot.provider_submissions, snapshot.tool_invocations, snapshot.effects)),
            "independent same-scope store, provider and journal observations are required")
    for reservation in snapshot.reservations:
        require(reservation.task_id == scope.task_id() and bool(reservation.run_id and reservation.runtime_epoch)
                and bool(re.fullmatch(r"v2:[0-9a-f]{64}", reservation.request_digest))
                and type(reservation.projected_terminal) is bool, "incomplete durable reservation observation")
    for root in snapshot.roots:
        require(bool(root.id and root.run_id) and sha256(root.digest)
                and (root.completed_result_sha256 is None or sha256(root.completed_result_sha256)),
                "incomplete durable root observation")
    for receipt in snapshot.canonical_mcp:
        require(bool(receipt.call_id and receipt.run_id) and sha256(receipt.result_sha256)
                and type(receipt.sequence) is int and receipt.sequence >= 0
                and receipt.completeness and receipt.outcome, "incomplete canonical MCP receipt observation")


def check_cut(binding: Binding, runtime: Running, snapshot: Snapshot) -> None:
    cut = tuple(ANCHORS).index(binding.cut_id)
    expected_reservations = int(cut >= 1)
    expected_roots = int(cut >= 3)
    expected_effects = int(cut >= 4)
    expected_receipts = int(cut == 5)
    observed = (len(snapshot.reservations), len(snapshot.roots), snapshot.provider_submissions, snapshot.tool_invocations,
                snapshot.effects, len(snapshot.canonical_mcp))
    expected = (expected_reservations, expected_roots, expected_effects, expected_effects,
                expected_effects, expected_receipts)
    if observed != expected:
        raise NotExercised("independent store and peer observations do not establish the intended cut")
    if snapshot.reservations:
        reservation = snapshot.reservations[0]
        expected_dispatch = "claimed" if expected_roots else "accepted"
        if (reservation.runtime_epoch != runtime.runtime_epoch or reservation.projected_terminal
                or any(root.completed_result_sha256 is not None for root in snapshot.roots)
                or any(receipt.outcome != "succeeded" or receipt.completeness != "complete"
                       for receipt in snapshot.canonical_mcp)
                or reservation.dispatch_state != expected_dispatch
                or any(item.run_id != reservation.run_id for item in (*snapshot.roots, *snapshot.canonical_mcp))):
            raise NotExercised("durable reservation, root or receipt provenance differs at the cut")


@dataclass(frozen=True)
class TaskReadback:
    task_id: str
    run_id: str
    state: str
    recovery_state: str | None
    result_sha256: str | None
    effect_receipts: tuple[McpReceipt, ...]
    receipt_sha256: str


@dataclass(frozen=True)
class RunEventsReadback:
    requested_run_id: str
    response_run_id: str | None
    status: int
    gap_reason: str | None
    refusal_code: str | None
    # Keep correlated successful public terminal events separate from errors.
    successful_terminals: int
    receipt_sha256: str


@dataclass(frozen=True)
class ReplayReadback:
    send: SendObservation
    send_response: TaskReadback
    get_task: TaskReadback
    run_events: RunEventsReadback
    safe_nondispatch_authority_sha256: str | None


class ReplayClient(Protocol):
    def replay_same_request(self, runtime: Running, deadline: float) -> ReplayReadback:
        """Send once through the admitted v1 identity endpoint and read GetTask and events."""
        ...


class CrashArm:
    def __init__(self, binding: Binding, scope: Scope, debugger: DebuggerTransport, observer: IndependentObserver):
        self.binding = binding
        self.scope = scope
        self.debugger = debugger
        self.observer = observer
        self.launched: Launched | None = None
        self.stopped: Stopped | None = None
        self.first_send: SendObservation | None = None
        self.before: Snapshot | None = None
        self.terminal: Terminal | None = None
        self.replacement: Running | None = None
        self.launch_issued = False
        self.observe_issued = False
        self.kill_issued = False
        self.abort_issued = False
        self.replay_issued = False

    def launch(self, deadline: float) -> Running:
        require(not self.launch_issued, "launch has already been issued for this arm")
        self.binding.verify(deadline)
        require(all(isinstance(value, str) and value for value in vars(self.scope).values())
                and sha256(self.scope.logical_request_sha256)
                and sha256(self.scope.expected_result_sha256),
                "exact owned row inputs and v1 request identity are required")
        remaining(deadline)
        self.launch_issued = True
        launch = self.debugger.launch_owned(self.binding, self.scope, deadline)
        remaining(deadline)
        launch.debugger.validate(self.scope.process_scope, self.binding.debugger)
        launch.runtime.candidate.validate(self.scope.process_scope, self.binding.binary)
        require(launch.runtime.scope == self.scope and launch.runtime.config_sha256 == self.binding.config.sha256
                and bool(launch.runtime.runtime_epoch and launch.session_id)
                and launch.breakpoint == self.binding.breakpoint
                and sha256(launch.runtime.readiness_receipt_sha256)
                and sha256(launch.ownership_receipt_sha256)
                and launch.parent_chain and launch.parent_chain[-1] == launch.debugger
                and all(item.scope == self.scope.process_scope and type(item.pid) is int
                        and item.pid > 1 and item.start_identity for item in launch.parent_chain)
                and len({item.pid for item in (*launch.parent_chain, launch.runtime.candidate)})
                    == len(launch.parent_chain) + 1, "debugger-owned launch or exact breakpoint is unconfirmed")
        self.launched = launch
        return launch.runtime

    def observe_cut(self, first_send: SendObservation, deadline: float) -> Snapshot:
        if self.launched is None or self.observe_issued or self.abort_issued:
            raise Blocked("one bound launch and one cut observation are required")
        check_send(first_send, self.launched.runtime)
        remaining(deadline)
        self.observe_issued = True
        stop = self.debugger.observe_stop(self.launched, first_send, deadline)
        remaining(deadline)
        if (stop.launch != self.launched or stop.breakpoint != self.binding.breakpoint
                or stop.reason != "breakpoint" or stop.all_stopped is not True or not stop.stop_id
                or stop.trigger_receipt_sha256 != first_send.request_receipt_sha256
                or not sha256(stop.debugger_receipt_sha256) or not sha256(stop.ownership_receipt_sha256)):
            raise NotExercised("debugger did not prove the exact all-stop breakpoint and owned inferior")
        self.stopped = stop
        snapshot = self.observer.snapshot(first_send, deadline)
        remaining(deadline)
        check_snapshot(snapshot, first_send)
        check_cut(self.binding, self.launched.runtime, snapshot)
        self.first_send = first_send
        self.before = snapshot
        return snapshot

    def hard_stop(self, deadline: float) -> Terminal:
        if self.stopped is None or self.before is None or self.kill_issued or self.abort_issued:
            raise Blocked("hard stop requires the verified cut and independent pre-state exactly once")
        remaining(deadline)
        self.kill_issued = True
        terminal = self.debugger.kill_owned_stopped_inferior(self.stopped, deadline)
        remaining(deadline)
        require(terminal.candidate == self.stopped.launch.runtime.candidate
                and terminal.debugger == self.stopped.launch.debugger and terminal.stop_id == self.stopped.stop_id
                and terminal.exit_signal == signal.SIGKILL and terminal.inferior_reaped is True
                and type(terminal.debugger_returncode) is int
                and sha256(terminal.ownership_receipt_sha256) and sha256(terminal.debugger_receipt_sha256),
                "exact inferior hard-stop or debugger terminal state is unconfirmed")
        self.terminal = terminal
        return terminal

    def settle_abort(self, deadline: float) -> AbortSettlement:
        """Reconcile the original launch with the parent's separate terminal reserve."""
        require(self.launch_issued and self.terminal is None and not self.abort_issued,
                "abort settlement requires one unsettled owned launch")
        remaining(deadline)
        self.abort_issued = True
        settled = self.debugger.settle_aborted_launch(self.scope, self.kill_issued, deadline)
        remaining(deadline)
        require(settled.scope == self.scope and settled.owned_processes_settled is True
                and sha256(settled.ownership_receipt_sha256), "owned launch terminal state is unconfirmed")
        if settled.candidate is not None:
            settled.candidate.validate(self.scope.process_scope, self.binding.binary)
        if settled.debugger is not None:
            settled.debugger.validate(self.scope.process_scope, self.binding.debugger)
        if self.launched is not None:
            require(settled.candidate == self.launched.runtime.candidate and settled.debugger == self.launched.debugger,
                    "abort settlement identifies different process handles")
        return settled

    def verify_replacement(self, replacement: Running, deadline: float) -> None:
        if self.terminal is None or self.launched is None or self.replacement is not None:
            raise Blocked("replacement requires observed terminal state of both original process handles")
        old = self.launched.runtime
        replacement.candidate.validate(self.scope.process_scope, self.binding.binary)
        require(replacement.scope == self.scope and replacement.config_sha256 == old.config_sha256
                and bool(replacement.runtime_epoch) and replacement.runtime_epoch != old.runtime_epoch
                and sha256(replacement.readiness_receipt_sha256)
                and replacement.readiness_receipt_sha256 != old.readiness_receipt_sha256
                and (replacement.candidate.pid, replacement.candidate.start_identity)
                    != (old.candidate.pid, old.candidate.start_identity),
                "replacement must use the same candidate, config, persistent state, peers and identity with a fresh epoch")
        remaining(deadline)
        self.replacement = replacement

    def verify_replay(self, client: ReplayClient, deadline: float) -> tuple[ReplayReadback, Snapshot]:
        if self.replacement is None or self.before is None or self.first_send is None or self.replay_issued:
            raise Blocked("replay requires the bound replacement and original independent evidence")
        remaining(deadline)
        self.replay_issued = True
        readback = client.replay_same_request(self.replacement, deadline)
        remaining(deadline)
        check_send(readback.send, self.replacement)
        require(readback.send.request_receipt_sha256 != self.first_send.request_receipt_sha256,
                "replay reused the original request observation")
        after = self.observer.snapshot(readback.send, deadline)
        remaining(deadline)
        check_snapshot(after, readback.send)
        sent, task, events = readback.send_response, readback.get_task, readback.run_events
        require(all(sha256(item.receipt_sha256) for item in (sent, task, events)),
                "exact single v1 replay, GetTask and run events observations are required")
        if len(after.reservations) != 1 or len(after.roots) != 1:
            raise Failed("replay did not settle to one original logical reservation and root")
        reservation, root = after.reservations[0], after.roots[0]
        identity = (reservation.task_id, reservation.run_id)
        if (identity != (sent.task_id, sent.run_id) or identity != (task.task_id, task.run_id)
                or root.run_id != identity[1] or events.requested_run_id != identity[1]):
            raise Failed("SendMessage, GetTask, store and root disagree on replay identity")
        if events.status == 200:
            require(events.response_run_id == root.run_id and events.gap_reason in (None, "retention-gap")
                    and events.refusal_code is None
                    and type(events.successful_terminals) is int and 0 <= events.successful_terminals <= 1,
                    "observed run history does not identify the original run and availability")
        else:
            require((events.status, events.refusal_code) in ((404, None), (503, None), (409, "TOOL_OUTCOME_UNKNOWN"))
                    and events.response_run_id is None
                    and events.gap_reason is None and events.successful_terminals == 0,
                    "run event availability is unconfirmed")
        if self.before.reservations:
            original = self.before.reservations[0]
            if identity != (original.task_id, original.run_id) or reservation.request_digest != original.request_digest:
                raise Failed("replay replaced the committed reservation or request digest")
        if self.before.roots and root.id != self.before.roots[0].id:
            raise Failed("replay replaced the original root")
        if (after.provider_submissions < self.before.provider_submissions
                or after.tool_invocations > 1 or after.effects > 1 or after.effects > after.tool_invocations
                or after.tool_invocations < self.before.tool_invocations or after.effects < self.before.effects
                or len(after.canonical_mcp) > 1 or any(item.run_id != identity[1] for item in after.canonical_mcp)):
            raise Failed("replay duplicated, lost or misattributed effect evidence")
        if any(item not in after.canonical_mcp for item in (*sent.effect_receipts, *task.effect_receipts)):
            raise Failed("replay published an effect receipt absent from the independent store readback")
        if self.before.canonical_mcp and (after.canonical_mcp != self.before.canonical_mcp
                                         or task.effect_receipts != self.before.canonical_mcp):
            raise Failed("replay changed or omitted the committed canonical MCP receipt")

        cut = tuple(ANCHORS).index(self.binding.cut_id)
        complete = task.state == "TASK_STATE_COMPLETED"
        unresolved = (task.state == "TASK_STATE_UNSPECIFIED"
                      and task.recovery_state == "claimed_execution_unconfirmed"
                      and task.result_sha256 is None and root.completed_result_sha256 is None
                      and not reservation.projected_terminal and events.successful_terminals == 0)
        if sent.state in ("TASK_STATE_COMPLETED", "TASK_STATE_UNSPECIFIED") and (
                (sent.state, sent.recovery_state, sent.result_sha256)
                != (task.state, task.recovery_state, task.result_sha256)):
            raise Failed("SendMessage and GetTask disagree on the settled replay outcome")
        if complete and (task.result_sha256 != self.scope.expected_result_sha256
                         or root.completed_result_sha256 != task.result_sha256
                         or events.refusal_code is not None
                         or not reservation.projected_terminal or after.tool_invocations != 1
                         or after.effects != 1 or len(after.canonical_mcp) != 1
                         or after.canonical_mcp[0].outcome != "succeeded"
                         or after.canonical_mcp[0].completeness != "complete"):
            raise Failed("replay reported completion without the expected result and durable effect evidence")
        if cut < 3 and (not complete or reservation.dispatch_state != "claimed"
                        or reservation.runtime_epoch != self.replacement.runtime_epoch):
            raise Failed("replay did not complete the safe unclaimed intent")
        if cut == 3:
            if complete and not sha256(readback.safe_nondispatch_authority_sha256):
                raise Failed("post-claim replay repeated execution without original host nondispatch evidence")
            if not complete and not (unresolved and after.tool_invocations == 0
                                     and after.effects == 0 and not after.canonical_mcp):
                raise Failed("post-claim replay lacked a valid outcome or repeated an unresolved effect")
        if cut == 4 and (not unresolved or after.canonical_mcp):
            raise Failed("unreceipted committed effect was replayed or represented as known completion")
        if cut == 5 and not (complete or unresolved):
            raise Failed("replay did not publish a supported task outcome backed by the original receipt")
        remaining(deadline)
        return readback, after
