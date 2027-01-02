const fs=require('fs'),vm=require('vm'),assert=require('assert');
for(const file of ['Live','SW1']){
 const source=fs.readFileSync(require('path').join(process.argv[2],file+'.html'),'utf8').split('<script>')[1].split('</script>')[0];
 const fields={};
 const document={getElementById:id=>fields[id]??={value:['bus','status'].includes(id)?'all':'',setAttribute(){},addEventListener(){}},addEventListener(){},querySelectorAll:()=>[],querySelector:()=>null};
 const context=vm.createContext({window:{},location:{pathname:file+'.html'},document,setInterval(){}});
 vm.runInContext(source,context);
 assert(fields.rows.innerHTML.includes('Yong ÷ run'));
 assert(fields.rows.innerHTML.includes('Winner score'));
 assert.equal(vm.runInContext('records.length',context),625);
 assert.equal(vm.runInContext('records.filter(r=>r.mode==="SW0").length',context),35);
 assert.equal(vm.runInContext('records.filter(r=>r.mode==="SW1").length',context),590);
 assert.equal(vm.runInContext('pairs().filter(r=>r.b).length',context),35);
 assert(!fields.lanes.innerHTML.includes('SCUC only'));
 assert(fields.repairs.hidden);
 const result=vm.runInContext("info(records.find(r=>r.id==='A73_D2_911'))",context);
 for(const part of ['The Blackouts','YongOptimization','82.00 s','58,828,241.08'])assert(result.includes(part),part);
 for(const r of vm.runInContext('records',context)){
  assert(!r.retest);
  if(r.scored && r.phys===0){
   assert.equal(r.cls,'issue');
   assert.equal(r.feas,1);
   assert.equal(r.status,'Scored · imbalance');
   assert.equal(r.ratio,null);
   assert(Math.abs(r.diff-100*(r.z-r.lead)/Math.abs(r.lead))<1e-8);
   context.testRow=r;
   assert(vm.runInContext("cell(testRow,'z')===num(testRow.z)",context));
   assert(vm.runInContext("cell(testRow,'diff').includes(pct(testRow.diff))",context));
   assert(vm.runInContext("info(testRow).includes(num(testRow.z,2)) && info(testRow).includes('power balance penalty')",context));
  }
  if(!r.scored){
   assert.equal(r.diff,null);
   assert.equal(r.delta,null);
  }
  if(r.cls==='pass'){
   assert.equal(r.phys,1);
   assert.equal(r.feas,1);
   assert(Math.abs(r.diff-100*(r.z-r.lead)/Math.abs(r.lead))<1e-8);
   if(r.yongTime)assert(Math.abs(r.ratio-r.yongTime/r.elapsed)<1e-8);
  }
 }
 for(const name of ['leaderboard','pair','history','attempts','results'])vm.runInContext("mode='"+name+"';paint()",context);
 vm.runInContext("mode='leaderboard';paint()",context);
 assert(fields.rows.innerHTML.includes('within 10%'));
 vm.runInContext("boardView='cases';paint()",context);
 assert(fields.rows.innerHTML.includes('fastest feasible time'));
 vm.runInContext("clearFilters();mode='leaderboard';paint()",context);
 assert(fields.rows.innerHTML.includes('Whole board'));
 assert(fields.rows.innerHTML.includes('Rival coverage'));
 // Exercise all combinations and match every case against the results tab.
 vm.runInContext(`
  const universe=D.boards.flatMap(g=>g.cases.map(c=>({...c,group:g})));
  for(const c of universe){
   const result=records.find(r=>r.id===c.id);
   const local=c.ranks.find(r=>r.team===localTeam);
   const eligible=result.scored && result.feas===1 && Number.isFinite(result.z) && Number.isFinite(result.elapsed) && result.elapsed>0;
   if(c.ok!==eligible||!!local!==eligible||c.imbalance!==(eligible&&result.phys===0)||(c.ok&&(local.z!==result.z||local.seconds!==result.elapsed)))
    throw Error('Case disagrees with results '+c.id);
  }
  for(let mask=0;mask<8;mask++){
   const keys=new Set(boardDims.filter((_,i)=>mask&(1<<i)).map(([k])=>k));
   const groups=makeGroups(universe,keys,100);
   if(groups.flatMap(g=>g.cases).length!==universe.length)throw Error('Lost cases');
   for(const g of groups){
    const entries=g.cases.filter(c=>c.ok).map(c=>c.ranks.find(r=>r.team===localTeam));
    if(!entries.length)continue;
    const local=g.ranks.find(r=>r.team===localTeam);
    if(g.matched!==entries.length||Math.abs(local.z-entries.reduce((s,x)=>s+x.z,0))>1e-10*Math.max(1,Math.abs(local.z))||
       Math.abs(local.seconds-entries.reduce((s,x)=>s+x.seconds,0)/entries.length)>1e-8)
     throw Error('Incorrect aggregate '+g.id);
   }
  }
  const testField=[[['A',30],['B',12]],[['A',10]]].map((xs,i)=>({ok:true,ranks:[{team:localTeam,z:20,seconds:3},...xs.map(([team,z])=>({team,z,seconds:1}))]}));
  const strict=aggregateBoard(testField),wide=aggregateBoard(testField,50);
  if(strict.ranks.length!==2||strict.matched!==2||wide.ranks.length!==3||wide.matched!==1||
     wide.ranks.find(x=>x.team==='B').tr!=null)throw Error('Coverage or speed cutoff failed');
 `,context);
 console.log(file,fields.overview.innerHTML,fields.note.innerHTML)
}
