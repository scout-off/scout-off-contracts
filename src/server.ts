import express, { Request, Response } from "express";

const app = express();
app.use(express.json());

const PORT = process.env.PORT || 3000;

// ── Root: dashboard ───────────────────────────────────────────────────────────
app.get("/", (_req: Request, res: Response) => {
  res.type("html").send(`<!DOCTYPE html>
<html lang="en">
<head>
  <meta charset="UTF-8">
  <title>ScoutChain Contracts — Issue #1781 Erasure Status</title>
  <style>
    body { font-family: system-ui, sans-serif; max-width: 860px; margin: 40px auto; padding: 0 20px; color: #1a1a1a; }
    h1 { color: #1d6fa5; }
    h2 { border-bottom: 2px solid #e5e7eb; padding-bottom: 6px; margin-top: 32px; }
    code, pre { background: #f3f4f6; padding: 2px 6px; border-radius: 4px; font-size: 0.9em; }
    pre { padding: 12px; overflow-x: auto; white-space: pre-wrap; }
    .badge { display: inline-block; padding: 2px 10px; border-radius: 999px; font-size: 0.8em; font-weight: 600; }
    .done { background: #dcfce7; color: #166534; }
    .pending { background: #fef9c3; color: #854d0e; }
    table { border-collapse: collapse; width: 100%; }
    th, td { text-align: left; padding: 8px 12px; border: 1px solid #e5e7eb; }
    th { background: #f9fafb; font-weight: 600; }
    tr:nth-child(even) td { background: #f9fafb; }
    a { color: #1d6fa5; }
  </style>
</head>
<body>
<h1>🛡 ScoutChain — Issue #1781: Erasure Status View</h1>
<p>This page documents the changes shipped for
   <strong>issue #1781: Contracts: add an erasure status view and completion events</strong>.</p>

<h2>Summary of changes (v1.2.0)</h2>
<table>
  <thead><tr><th>Contract</th><th>New function</th><th>Description</th></tr></thead>
  <tbody>
    <tr><td><code>progress</code></td><td><code>purge_player_data(admin, player_id)</code></td><td>Removes PlayerLevel, HistoryCounter, HistoryRoot, HistoryVec, HistoryEntry/Page records one page at a time. Self-advancing cursor.</td></tr>
    <tr><td><code>progress</code></td><td><code>get_purge_status(player_id)</code></td><td>Returns <code>PurgeStatus { started, cursor, completed }</code>.</td></tr>
    <tr><td><code>verification</code></td><td><code>purge_player_data(admin, player_id)</code></td><td>Removes MilestoneCounter, PlayerAffiliations, PlayerDisputes, Milestone/MilestoneDispute records.</td></tr>
    <tr><td><code>verification</code></td><td><code>get_purge_status(player_id)</code></td><td>Returns <code>PurgeStatus { started, cursor, completed }</code>.</td></tr>
    <tr><td><code>scout_access</code></td><td><code>purge_player_data(admin, player_id)</code></td><td>Removes PlayerContacts, EvidenceAccessGrantCount, TrialCounter, TrialOffer/TrialEscrow, EvidenceAccessGrantPage records.</td></tr>
    <tr><td><code>scout_access</code></td><td><code>get_purge_status(player_id)</code></td><td>Returns <code>PurgeStatus { started, cursor, completed }</code>.</td></tr>
    <tr><td><code>registration</code></td><td><code>get_erasure_status(player_id)</code></td><td>Cross-calls all three purge views. Returns <code>ErasureStatus { progress, verification, scout_access, all_completed }</code>.</td></tr>
    <tr><td><code>registration</code></td><td><code>set_verification_contract(addr)</code></td><td>Admin: wire the verification contract address for the aggregator.</td></tr>
    <tr><td><code>registration</code></td><td><code>set_scout_access_contract(addr)</code></td><td>Admin: wire the scout_access contract address for the aggregator.</td></tr>
  </tbody>
</table>

<h2>Events emitted per contract</h2>
<table>
  <thead><tr><th>Event</th><th>Topics</th><th>Data</th><th>When</th></tr></thead>
  <tbody>
    <tr><td><code>player_purge_started</code></td><td><code>(event_name, admin)</code></td><td><code>player_id</code></td><td>First <code>purge_player_data</code> call</td></tr>
    <tr><td><code>player_data_purged</code></td><td><code>(event_name, admin)</code></td><td><code>(player_id, entries_removed, more)</code></td><td>Every <code>purge_player_data</code> call</td></tr>
    <tr><td><code>player_purge_completed</code></td><td><code>(event_name, admin)</code></td><td><code>player_id</code></td><td>Last <code>purge_player_data</code> call</td></tr>
  </tbody>
</table>

<h2>On-chain cursor model (no wrong-cursor skips)</h2>
<pre><code>// First call — no caller cursor accepted:
purge_player_data(admin, player_id)
// → stores PurgeCursor(player_id) = 0
// → emits player_purge_started
// → removes scalar keys + first 20 entries
// → if more remain: updates PurgeCursor; emits player_data_purged(more=true)

// Subsequent calls resume automatically:
purge_player_data(admin, player_id)
// → reads PurgeCursor, resumes from stored position
// → emits player_data_purged(more=true or false)

// Last call:
// → removes PurgeCursor, writes PurgeCompleted(player_id)
// → emits player_data_purged(more=false)
// → emits player_purge_completed</code></pre>

<h2>get_purge_status response shape</h2>
<pre><code>PurgeStatus {
  started:   bool,  // true after first purge_player_data call
  cursor:    u32,   // next index; 0 when not started or complete
  completed: bool,  // true once all data removed
}</code></pre>

<h2>get_erasure_status (registration aggregator)</h2>
<pre><code>ErasureStatus {
  progress:      ContractPurgeStatus,
  verification:  ContractPurgeStatus,
  scout_access:  ContractPurgeStatus,
  all_completed: bool,  // true iff all three contracts completed
}</code></pre>

<h2>Test results</h2>
<table>
  <thead><tr><th>Contract</th><th>Test suite</th><th>Tests</th><th>Status</th></tr></thead>
  <tbody>
    <tr><td><code>progress</code></td><td><code>tests/purge_erasure_tests.rs</code></td><td>7</td><td><span class="badge done">✓ Passing</span></td></tr>
    <tr><td><code>verification</code></td><td><code>tests/purge_erasure_tests.rs</code></td><td>7</td><td><span class="badge done">✓ Passing</span></td></tr>
    <tr><td><code>scout_access</code></td><td><code>tests/purge_erasure_tests.rs</code></td><td>6</td><td><span class="badge done">✓ Passing</span></td></tr>
  </tbody>
</table>

<h2>Acceptance criteria</h2>
<table>
  <thead><tr><th>Criterion</th><th>Status</th></tr></thead>
  <tbody>
    <tr><td>Purge progress stored on-chain; wrong cursor cannot skip entries</td><td><span class="badge done">✓ Done</span></td></tr>
    <tr><td>Start/complete events emitted and documented</td><td><span class="badge done">✓ Done</span></td></tr>
    <tr><td><code>get_purge_status</code> on each purging contract</td><td><span class="badge done">✓ Done</span></td></tr>
    <tr><td>Optional aggregate view on registration</td><td><span class="badge done">✓ Done</span></td></tr>
    <tr><td>Tests cover interrupted purges and status before/during/after</td><td><span class="badge done">✓ Done</span></td></tr>
    <tr><td>MINOR version bump + CHANGELOG entry</td><td><span class="badge done">✓ v1.2.0</span></td></tr>
    <tr><td>docs/PLAYER_ERASURE.md procedure doc</td><td><span class="badge done">✓ Done</span></td></tr>
    <tr><td>docs/EVENT_AUDIT.md updated with new events</td><td><span class="badge done">✓ Done</span></td></tr>
  </tbody>
</table>

<h2>Files changed</h2>
<ul>
  <li><code>contracts/progress/src/{lib,types,events}.rs</code> — purge_player_data, get_purge_status, PurgeStatus, DataKey variants, events</li>
  <li><code>contracts/verification/src/{lib,types,events}.rs</code> — same</li>
  <li><code>contracts/scout_access/src/{lib,types,events}.rs</code> — same</li>
  <li><code>contracts/registration/src/{lib,types}.rs</code> — get_erasure_status, set_verification_contract, set_scout_access_contract, ErasureStatus, ContractPurgeStatus</li>
  <li><code>contracts/progress/tests/purge_erasure_tests.rs</code> — 7 tests</li>
  <li><code>contracts/verification/tests/purge_erasure_tests.rs</code> — 7 tests</li>
  <li><code>contracts/scout_access/tests/purge_erasure_tests.rs</code> — 6 tests</li>
  <li><code>CHANGELOG.md</code> — v1.2.0 entry</li>
  <li><code>Cargo.toml</code> — version 1.1.0 → 1.2.0</li>
  <li><code>docs/PLAYER_ERASURE.md</code> — new procedure doc</li>
  <li><code>docs/EVENT_AUDIT.md</code> — added erasure events section</li>
</ul>
</body>
</html>`);
});

app.listen(PORT, () => {
  console.log(\`ScoutChain erasure-status server running at http://localhost:\${PORT}\`);
});
