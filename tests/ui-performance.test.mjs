import {test} from 'node:test';
import assert from 'node:assert/strict';
import {readFileSync} from 'node:fs';
import vm from 'node:vm';
const base=readFileSync(new URL('../ui/js/base.js',import.meta.url),'utf8');
const cacheSource=base.slice(base.indexOf('const CACHE_MS ='),base.indexOf('let versionCache ='));
function cache(){
 const calls=[];let renders=0,now=10000;
 const invoke=()=>new Promise((resolve,reject)=>calls.push({resolve,reject}));
 const context=vm.createContext({invoke,call:invoke,state:{route:'library'},render:()=>{renders++;},Date:{now:()=>now}});
 vm.runInContext(cacheSource,context);
 return {context,calls,run:s=>vm.runInContext(s,context),advance:()=>{now+=3000;},get renders(){return renders;}};
}
test('concurrent cold library reads share one request',async()=>{
 const c=cache();const a=c.run('listInstances()'),b=c.run('listInstances()');
 assert.equal(c.calls.length,1);c.calls[0].resolve([{id:'a'}]);assert.deepEqual(await a,await b);
});
test('repeated navigation uses fresh cache without disk requests',async()=>{
 const c=cache();const a=c.run('listInstances()');c.calls[0].resolve([{id:'a'}]);await a;
 for(let n=0;n<20;n++)await c.run('listInstances()');assert.equal(c.calls.length,1);
 c.advance();await c.run('listInstances()');await c.run('listInstances()');assert.equal(c.calls.length,2);
 c.calls[1].resolve([{id:'b'}]);await new Promise(r=>setImmediate(r));assert.equal(c.renders,1);
});
test('late read cannot overwrite a refreshed library',async()=>{
 const c=cache();const old=c.run('listInstances()');c.run('refresh()');const fresh=c.run('listInstances()');
 assert.equal(c.calls.length,2);c.calls[1].resolve([{id:'new'}]);await fresh;c.calls[0].resolve([{id:'old'}]);await old;
 assert.equal((await c.run('listInstances()'))[0].id,'new');
});
test('failed cold read can be retried',async()=>{
 const c=cache();const a=c.run('listInstances()');c.calls[0].reject(Error('disk'));await assert.rejects(a);
 const b=c.run('listInstances()');assert.equal(c.calls.length,2);c.calls[1].resolve([]);await b;
});
const boot=readFileSync(new URL('../ui/js/boot.js',import.meta.url),'utf8');
const logSource=boot.slice(boot.indexOf('const LOG_MAX_LINES'),boot.indexOf('const SKIP_REASONS'));
test('hidden-window log backlog stays bounded and retains latest lines',()=>{
 const handlers={};let frames=0;
 const context=vm.createContext({state:{logId:'game'},listen:(name,fn)=>{handlers[name]=fn;},requestAnimationFrame:()=>{frames++;}});
 vm.runInContext(logSource,context);
 for(let n=0;n<100;n++)handlers['game-log']({payload:['game',Array.from({length:1000},(_,i)=>`${n}:${i}`)]});
 assert.equal(vm.runInContext('logQueue.length',context),3000);
 assert.equal(vm.runInContext('logQueue[0]',context),'97:0');
 assert.equal(vm.runInContext('logQueue.at(-1)',context),'99:999');assert.equal(frames,1);
});

test('slow reads are fresh when they complete',async()=>{
 const c=cache();const pending=c.run('listInstances()');c.advance();
 c.calls[0].resolve([{id:'a'}]);await pending;await c.run('listInstances()');
 assert.equal(c.calls.length,1);
});

test('screenshots tab reuses cached list across navigation and refreshes on mutation',async()=>{
 const c=cache();c.context.state.route='shots';
 const a=c.run('listScreenshots()'),b=c.run('listScreenshots()');
 assert.equal(c.calls.length,1);c.calls[0].resolve([{instance_id:'a',instance_name:'Pack',file:'1.png',modified:1}]);
 assert.deepEqual(await a,await b);
 for(let n=0;n<10;n++)await c.run('listScreenshots()');
 assert.equal(c.calls.length,1);
 c.advance();await c.run('listScreenshots()');assert.equal(c.calls.length,2);
 c.calls[1].resolve([{instance_id:'a',instance_name:'Renamed',file:'1.png',modified:1}]);
 await new Promise(r=>setImmediate(r));assert.equal(c.renders,1);
 c.run('refresh()');const p=c.run('listScreenshots()');assert.equal(c.calls.length,3);c.calls[2].resolve([]);await p;
});

test('i18n tr cache stays isolated per locale and preserves pattern translations',()=>{
 const i18n=readFileSync(new URL('../ui/i18n.js',import.meta.url),'utf8');
 const en=readFileSync(new URL('../ui/locales/en.js',import.meta.url),'utf8');
 const ctx=vm.createContext({});
 vm.runInContext(i18n+'\n'+en+'\nthis.tr=tr;this.setLang=l=>{LANG=l};this.addLocale=addLocale;',ctx);
 ctx.addLocale('fr',{'Alle Mods sind aktuell':'Tous les mods sont à jour'},{'^(\\d+) Mods aktualisiert$':'$1 mods mis à jour'});
 ctx.setLang('en');
 assert.equal(ctx.tr('4 Mods aktualisiert'),'4 mods updated');
 assert.equal(ctx.tr('4 Mods aktualisiert'),'4 mods updated');
 assert.equal(ctx.tr('Alle Mods sind aktuell'),'All mods are up to date');
 assert.equal(ctx.tr('Sodium'),'Sodium');
 ctx.setLang('fr');
 assert.equal(ctx.tr('4 Mods aktualisiert'),'4 mods mis à jour');
 assert.equal(ctx.tr('Alle Mods sind aktuell'),'Tous les mods sont à jour');
 ctx.setLang('de');
 assert.equal(ctx.tr('4 Mods aktualisiert'),'4 Mods aktualisiert');
 ctx.setLang('en');
 assert.equal(ctx.tr('4 Mods aktualisiert'),'4 mods updated');
});

test('listRecent keeps limit changes isolated and does not serve stale lower-limit cache',async()=>{
 const fullCacheSource=base.slice(base.indexOf('const CACHE_MS ='),base.indexOf('// Same idea for the account list:'));
 const calls=[];let renders=0,now=10000;
 const invoke=(cmd,args)=>new Promise((resolve,reject)=>calls.push({cmd,args,resolve,reject}));
 const ctx=vm.createContext({invoke,call:invoke,state:{route:'home'},render:()=>{renders++;},Date:{now:()=>now}});
 vm.runInContext(fullCacheSource,ctx);
 const p3=vm.runInContext('listRecent(3)',ctx);
 assert.equal(calls.length,1);assert.equal(calls[0].args.limit,3);
 calls[0].resolve([{target:'w1'},{target:'w2'},{target:'w3'}]);
 assert.equal((await p3).length,3);
 // Raising limit to 6 starts a new fetch; concurrent call for 6 must share the in-flight request, not return stale 3-item cache.
 const p6a=vm.runInContext('listRecent(6)',ctx);
 const p6b=vm.runInContext('listRecent(6)',ctx);
 assert.equal(calls.length,2);assert.equal(calls[1].args.limit,6);
 calls[1].resolve([{target:'w1'},{target:'w2'},{target:'w3'},{target:'w4'},{target:'w5'},{target:'w6'}]);
 assert.equal((await p6a).length,6);assert.equal((await p6b).length,6);
 // Rejected fetch for a new limit must not leave old cache valid under the new limit.
 const p2fail=vm.runInContext('listRecent(2)',ctx);
 calls[2].reject(new Error('io'));
 assert.equal((await p2fail).length,0);
 const p2retry=vm.runInContext('listRecent(2)',ctx);
 assert.equal(calls.length,4);
 calls[3].resolve([{target:'w1'},{target:'w2'}]);
 assert.equal((await p2retry).length,2);
});
