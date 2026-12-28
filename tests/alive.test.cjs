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
