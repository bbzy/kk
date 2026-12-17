const test = require('node:test');
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');
const html = fs.readFileSync('compare.html', 'utf8');
const data = html.match(/<script id="measurements" type="application\/json">(.+?)<\/script>/s)[1];
const script = html.match(/<script>(.+?)<\/script>/s)[1];

function mount() {
  const ids = new Map();
  for (const [, key] of html.matchAll(/ id="([^"]+)"/g)) {
    ids.set(key, {
      value: ['metric','base'].includes(key) ? '1' : '',
      querySelector() { return null; },
      setAttribute(name, value) { this[name] = value; }
    });
  }
  const sorts = [...html.matchAll(/data-sort="([^"]+)">([^<]+)/g)].map(([,sort,textContent]) => ({dataset:{sort},textContent}));
  const get = key => ids.get(key);
  get("measurements").textContent = data;
  vm.runInNewContext(script, {document:{getElementById:get,querySelectorAll:()=>sorts}});
  return { get, sorts };
}

test('61 groups preserve the archived timing and every sample', () => {
  const d = JSON.parse(data);
  const tsv = fs.readFileSync('head-to-head.tsv','utf8').trim().split('\n').slice(1);
  assert.equal(d.main.length,61);
  for (const [i,raw] of tsv.entries()) {
    const [id,mode,n,h,a,b] = raw.split('\t');
    const [c,m,count,v1,before,after] = d.main[i];
    assert.deepEqual([c,m,count,v1[1],before[1],after[1]],[id,mode,+n,+h,+a,+b]);
    assert.ok(d.names[id]);
    for (const [j,series] of d.wall[i].entries()) {
      assert.equal(series.length,id==='R03'?4:12);
      const median = series.slice(-count).sort((x,y)=>x-y);
      const middle = (median[Math.floor(count/2)] + median[Math.floor((count-1)/2)])/2;
      assert.ok(Math.abs(middle - d.main[i][3+j][1])<0.006);
      assert.ok(Math.abs(series[0] - d.main[i][3+j][0])<0.006);
    }
  }
});

test('filters, history, sorting, details and reset', () => {
  const {get,sorts} = mount();
  const rows = () => [...get('rows').innerHTML.matchAll(/<tr data-i="(\d+)"/g)].map(x=>+x[1]);
  assert.equal(rows().length,61);
  get('mode').value='watchman'; get('mode').oninput();
  assert.equal(rows().length,31);
  get('search').value='s02'; get('search').oninput();
  assert.equal(rows().length,1);
  get('rows').onclick({target:{closest:()=>({dataset:{i:String(rows()[0])}})}});
  assert.match(get('rows').innerHTML,/正式/);
  get('base').value='0'; get('metric').value='0'; get('metric').oninput();
  assert.match(get('count').textContent,/首轮预热.*历史对照/);
  get('reset').onclick();
  get('loss').checked=true; get('loss').oninput();
  const d = JSON.parse(data);
  assert.equal(rows().length, d.main.filter(r=>r[5][1]>r[4][1]).length);
  get('reset').onclick();
  sorts.find(x=>x.dataset.sort==='delta').onclick();
  const order=rows().map(i=>d.main[i][4][1]-d.main[i][5][1]);
  assert.equal(order.length,61);
  assert.ok(order.every((n,i)=>!i||n<=order[i-1]));
  get('category').value='R';get('category').oninput();
  assert.equal(rows().length,20);
  get('reset').onclick();
  assert.equal(rows().length,61);
});

test('24 matched pairs have their own view', () => {
  const {get} = mount();
  get('pairTab').onclick();
  assert.ok(get('matrix').hidden && !get('pairs').hidden);
  assert.equal((get('pairRows').innerHTML.match(/<tr>/g)||[]).length,24);
  assert.equal((get('pairCards').innerHTML.match(/<article>/g)||[]).length,3);
  for (const {id,p} of JSON.parse(data).paired) {
    assert.equal(p.length,8);
    assert.equal(p.filter(pair=>pair[1]==='AB').length,4);
    assert.equal(p.filter(pair=>pair[1]==='BA').length,4);
    assert.ok(get('pairCards').innerHTML.includes(JSON.parse(data).names[id]));
  }
  get('mainTab').onclick();
  assert.equal(get('matrix').hidden,false);
});

test('paired cards and every displayed pair match the recomputed export', () => {
  const read = file => fs.readFileSync(file, 'utf8').trimEnd().split('\n').slice(1).map(s => s.split('\t'));
  const pairs = read('paired/pairs.tsv');
  const summary = read('paired/summary.tsv');
  const d = JSON.parse(data).paired;
  assert.deepEqual(d.map(x=>x.id), ['restored','continuous','path']);
  for (const {id,a,b,p} of d) {
    for (const [v,stats] of [['control',a],['candidate',b]]) {
      const row = summary.find(r=>r[0]===id && r[1]===v);
      assert.equal(+row[2],80);
      assert.deepEqual(stats,row.slice(3,5).map(Number));
    }
    const actual = pairs.filter(r=>r[0]===id).map(r=>[+r[1],r[2],+r[3],+r[4]]);
    assert.deepEqual(p, actual);
  }
});

test('local references in the report, reproduction notes and build records resolve', () => {
  const path = require('node:path');
  for (const doc of ['README.md','REPORT.md','baseline/BUILD.md']) {
    const body = fs.readFileSync(doc,'utf8');
    assert.doesNotMatch(body, /\{\{\w+\}\}|undefined|NaN/);
    for (const [,ref] of body.matchAll(/\]\(([^)]+)\)/g)) {
      assert.ok(fs.existsSync(path.resolve(path.dirname(doc),ref)), doc+' '+ref);
    }
  }
});
