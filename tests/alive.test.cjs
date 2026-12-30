// Run with node tests/alive.test.cjs. Exercise the same projection as the WebView.
const assert = require('node:assert/strict');
const path = require('node:path');
const html = require('node:fs').readFileSync(path.join(__dirname, '../ui/index.html'), 'utf8');
const start = html.indexOf('function estimateEnemies(');
const end = html.indexOf('function render(forceDom)', start);
assert.ok(start >= 0 && end > start);
const estimate = new Function(html.slice(start, end) + ';return estimateEnemies')();

const squad = {id: 37, is_mine: true, players: [], estimated_alive: 2};
const rival = {id: 8, players: [{name: 'Cedar', status: 'alive'}], category: 'alive',
  estimated_alive: 2, unknown_slots: 1, dead_count: 0, last_activity_ms: 1000};
const data = {team_size: 2, teams: [squad, rival]};
const badge = {team: 35, slot: null, at_ms: 3000};
const named = {team: 8, slot: 0, at_ms: 2500};
const project = (confirmed_count, sightings, extra = {}) => estimate({
  ...data, ...extra, enemy_evidence: {cap: 1, confirmed_count, sightings}
});

for (const reset of [false, true]) {
  const first = reset ? {...named, slot: null} : named;
  const result = project(null, [first, badge], reset ? {feed_teams: []} : {});
  assert.equal(result.seen, null);
  assert.deepEqual(result.feed.filter(t => !t.is_mine).map(t => [t.id, t.category]),
    [[8, 'uncertain'], [35, 'uncertain']]);
}
const resolved = project(1, [badge]);
assert.equal(resolved.teams.find(t => t.id === 8).category, 'excluded');
assert.equal(resolved.teams.find(t => t.id === 35).category, 'partial');
const renamed = project(1, [named], {feed_teams: [{...rival, players: [{name: 'CedarFox', status: 'alive'}]}]});
assert.equal(renamed.feed[0].estimated_alive, 1);
assert.equal(renamed.feed[0].players[0].estimate, undefined);
assert.equal(data.teams.length, 2);
assert.equal(rival.players[0].estimate, undefined);

// Null sightings (no fresh HUD window yet, e.g. map/inventory gap or restore) with candidates <= cap
// must keep logged enemy cards intact instead of flipping every team to uncertain.
const noWindow = estimate({
  ...data,
  enemy_evidence: {cap: 48, confirmed_count: null, sightings: null},
});
assert.equal(noWindow.seen, null);
assert.equal(noWindow.teams.find(t => t.id === 8).category, 'alive');
assert.equal(noWindow.teams.find(t => t.id === 8).players[0].estimate, undefined);

// Multi-enemy conflict (cap: 2 with 3 sightings -> confirmed_count: null, sightings != null)
// marks candidates uncertain without excluding any team.
const conflict2 = estimate({
  team_size: 2,
  teams: [
    squad,
    {...rival, id: 8},
    {...rival, id: 9, players: [{name: 'Birch', status: 'alive'}]},
    {...rival, id: 10, players: [{name: 'Maple', status: 'alive'}]},
  ],
  enemy_evidence: {
    cap: 2,
    confirmed_count: null,
    sightings: [
      {team: 8, slot: 0, at_ms: 1000},
      {team: 9, slot: 0, at_ms: 1500},
      {team: 10, slot: 0, at_ms: 2000},
    ],
  },
});
assert.equal(conflict2.seen, null);
assert.deepEqual(
  conflict2.teams.filter(t => !t.is_mine).map(t => [t.id, t.category]),
  [[8, 'uncertain'], [9, 'uncertain'], [10, 'uncertain']],
);

// Excluding a knocked player clears knocked_count on the projected card.
const excludedKnock = estimate({
  team_size: 2,
  teams: [
    squad,
    {
      id: 10,
      players: [
        {name: 'Alpha', status: 'alive'},
        {name: 'Bravo', status: 'knocked', knocked_secs: 15},
      ],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 0,
      dead_count: 0,
      knocked_count: 1,
      last_activity_ms: 2000,
    },
    {
      id: 11,
      players: [{name: 'Gamma', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 0,
      last_activity_ms: 2100,
    },
  ],
  enemy_evidence: {
    cap: 2,
    confirmed_count: 2,
    sightings: [
      {team: 10, slot: 0, at_ms: 2000},
      {team: 11, slot: 0, at_ms: 2100},
    ],
  },
});
const proj10 = excludedKnock.teams.find(t => t.id === 10);
assert.equal(proj10.category, 'partial');
assert.equal(proj10.estimated_alive, 1);
assert.equal(proj10.knocked_count, 0);
assert.equal(proj10.players[1].estimate, 'excluded');

// Active unnamed knocks survive on unexcluded mixed cards and clear when full excludes unknown slots.
const unnamedKnockMixed = estimate({
  team_size: 2,
  teams: [
    squad,
    {
      id: 10,
      players: [{name: 'Alpha', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 1,
      last_activity_ms: 2000,
    },
    {
      id: 11,
      players: [{name: 'Gamma', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 0,
      last_activity_ms: 2100,
    },
  ],
  enemy_evidence: {
    cap: 3,
    confirmed_count: 1,
    sightings: [{team: 10, slot: 0, at_ms: 2000}],
  },
});
const proj10Mixed = unnamedKnockMixed.teams.find(t => t.id === 10);
assert.equal(proj10Mixed.category, 'mixed');
assert.equal(proj10Mixed.unknown_slots, 1);
assert.equal(proj10Mixed.knocked_count, 1);

const unnamedKnockFull = estimate({
  team_size: 2,
  teams: [
    squad,
    {
      id: 10,
      players: [{name: 'Alpha', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 1,
      last_activity_ms: 2000,
    },
    {
      id: 11,
      players: [{name: 'Gamma', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 0,
      last_activity_ms: 2100,
    },
  ],
  enemy_evidence: {
    cap: 2,
    confirmed_count: 2,
    sightings: [
      {team: 10, slot: 0, at_ms: 2000},
      {team: 11, slot: 0, at_ms: 2100},
    ],
  },
});
const proj10Full = unnamedKnockFull.teams.find(t => t.id === 10);
assert.equal(proj10Full.category, 'partial');
assert.equal(proj10Full.unknown_slots, 0);
assert.equal(proj10Full.knocked_count, 0);

// Full-roster (unknown_slots === 0) unnamed knock survives on unexcluded mixed card.
const fullRosterUnnamed = estimate({
  team_size: 2,
  teams: [
    squad,
    {
      id: 10,
      players: [
        {name: 'Alpha', status: 'alive'},
        {name: 'Bravo', status: 'alive'},
      ],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 0,
      dead_count: 0,
      knocked_count: 1,
      last_activity_ms: 2000,
    },
    {
      id: 11,
      players: [{name: 'Gamma', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 0,
      last_activity_ms: 2100,
    },
  ],
  enemy_evidence: {
    cap: 3,
    confirmed_count: 1,
    sightings: [{team: 10, slot: 0, at_ms: 2000}],
  },
});
const proj10FullRoster = fullRosterUnnamed.teams.find(t => t.id === 10);
assert.equal(proj10FullRoster.category, 'mixed');
assert.equal(proj10FullRoster.knocked_count, 1);

// teamOnly + full clamps namedKnocks to estimated_alive (1).
const teamOnlyFullClamp = estimate({
  team_size: 2,
  teams: [
    squad,
    {
      id: 10,
      players: [
        {name: 'Alpha', status: 'knocked', knocked_secs: 15},
        {name: 'Bravo', status: 'knocked', knocked_secs: 10},
      ],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 0,
      dead_count: 0,
      knocked_count: 2,
      last_activity_ms: 2000,
    },
  ],
  enemy_evidence: {
    cap: 1,
    confirmed_count: 1,
    sightings: [{team: 10, slot: null, at_ms: 3000}],
  },
});
const proj10Clamp = teamOnlyFullClamp.teams.find(t => t.id === 10);
assert.equal(proj10Clamp.estimated_alive, 1);
assert.equal(proj10Clamp.knocked_count, 1);

// teamOnly + full preserves unnamed knock on a single confirmed_unknown_alive slot.
const teamOnlyConfirmedUnk = estimate({
  team_size: 2,
  teams: [
    squad,
    {
      id: 10,
      players: [{name: 'Alpha', status: 'dead'}],
      category: 'partial',
      estimated_alive: 1,
      unknown_slots: 1,
      dead_count: 1,
      knocked_count: 1,
      last_activity_ms: 2000,
    },
    {
      id: 11,
      players: [{name: 'Gamma', status: 'alive'}],
      category: 'alive',
      estimated_alive: 2,
      unknown_slots: 1,
      dead_count: 0,
      knocked_count: 0,
      last_activity_ms: 2100,
    },
  ],
  enemy_evidence: {
    cap: 2,
    confirmed_count: 2,
    sightings: [
      {team: 10, slot: null, at_ms: 2000},
      {team: 11, slot: 0, at_ms: 2100},
    ],
  },
});
const proj10Confirmed = teamOnlyConfirmedUnk.teams.find(t => t.id === 10);
assert.equal(proj10Confirmed.confirmed_unknown_alive, true);
assert.equal(proj10Confirmed.knocked_count, 1);

// Reset Log keeps scoreboard totals and opponent confirmation while hiding cleared cards.
const badgeBeforeReset = {team: 35, slot: null, at_ms: 1500, in_feed: true};
const badgeAfterReset = {team: 35, slot: null, at_ms: 1500, in_feed: false};
const beforeReset = estimate({
  team_size: 2,
  teams: [squad],
  feed_teams: null,
  enemy_evidence: {cap: 1, confirmed_count: 1, sightings: [badgeBeforeReset]},
});
const afterReset = estimate({
  team_size: 2,
  teams: [squad],
  feed_teams: [],
  enemy_evidence: {cap: 1, confirmed_count: 1, sightings: [badgeAfterReset]},
});
assert.equal(beforeReset.teams.length, 2);
assert.equal(afterReset.teams.length, 2);
assert.equal(beforeReset.seen, 1);
assert.equal(afterReset.seen, 1);
assert.ok(afterReset.teams.some(t => t.id === 35));
assert.deepEqual(afterReset.feed, []);
// A new post-reset badge knock brings #35 back into the visible feed cards.
const afterNewKnock = estimate({
  team_size: 2,
  teams: [squad],
  feed_teams: [],
  enemy_evidence: {cap: 1, confirmed_count: 1, sightings: [{team: 35, slot: null, at_ms: 11000, in_feed: true}]},
});
assert.deepEqual(afterNewKnock.feed.map(t => t.id), [35]);
