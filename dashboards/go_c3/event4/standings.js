// Each case contributes once. Rebuild ranks from its raw Z and elapsed time,
// never by averaging ranks, gaps, or the means of differently sized networks.
const localTeam='Surge / Xepa';
const boardDims=[['mode','SW0 / SW1'],['bus','Network'],['div','Division']];
let boardParent=null,boardHome=null;
let boardView='whole',boardFocus='',boardSort='',boardDir=1,boardAll=false;
let boardBy=new Set(),boardCoverage=100,boardPeers=false,boardTime=false;
function verifiedRecord(row){
 const check=D.checkedRuns?.[row.id];
 if(!check||!['results','leaderboard','pair'].includes(mode))return row;
 if(!check.display)return {...row,check};
 return {...row,...check[check.display],check,[check.display==='imbalance'?'priorScored':'original']:row};
}
function resetBoard(){
 boardTime=false;boardBy.clear();boardCoverage=100;boardView='whole';boardPeers=false;
}
function setBoardView(view){
 reset();boardPeers=false;$('query').value='';
 if(view==='whole'||view==='cases'){
  boardBy.clear();boardView=view;
 }else{
  if(boardBy.has(view))boardBy.delete(view);
  else boardBy.add(view);
  boardView=boardBy.size?'groups':'whole';
 }
}
document.addEventListener('change',e=>{
 if(e.target.id==='lbCoverage'){
  boardCoverage=+e.target.value;boardPeers=false;page=0;paint();
 }else if(e.target.id==='lbSort'){
  boardSort=e.target.value;boardDir=['z','best','gap','ratio'].includes(boardSort)?-1:1;page=0;paint();
 }
});
function openRank(id){
 const at={page,boardSort,boardDir,focus:boardFocus};
 if(!boardFocus)boardHome=at;
 if(boardFocus&&boardParent?.focus===id){
  ({page,boardSort,boardDir}=boardParent);boardParent=null;
 }else{
  if(boardFocus)boardParent=at;
  page=0;boardSort='';boardDir=1;
 }
 boardFocus=id;boardAll=false;boardPeers=false;
}
function backRank(){
 const at=boardParent||boardHome;
 boardParent=null;boardAll=false;boardPeers=false;
 if(at)({page,boardSort,boardDir,focus:boardFocus}=at);
 else reset();
}
const groupLabel=g=>[
 g.mode?'<span class="tag '+g.mode+'">'+g.mode+'</span>':'',
 g.bus?num(g.bus)+' buses':'',g.div||''
].filter(Boolean).join(' <em>/</em> ')||'Whole board';
function sumOf(rows,metric){
 let sum=0,correction=0;
 for(const row of rows){
  const value=metric(row),next=sum+value;
  correction+=Math.abs(sum)>=Math.abs(value)?(sum-next)+value:(value-next)+sum;
  sum=next;
 }
 return sum+correction;
}
const relativeZ=(ours,other)=>val(ours)&&val(other)&&other!==0?100*(ours-other)/Math.abs(other):null;
function aggregateBoard(cases,coverage=100){
 const passed=cases.filter(c=>c.ok),counts=new Map();
 for(const c of passed)for(const r of c.ranks)counts.set(r.team,(counts.get(r.team)||0)+1);
 const field=[...counts.keys()].filter(team=>100*counts.get(team)>=coverage*passed.length);
 const names=new Set(field);
 const sample=passed.filter(c=>c.ranks.filter(r=>names.has(r.team)).length===field.length);
 const ranks=sample.length?field.map(team=>{
  const results=sample.map(c=>c.ranks.find(r=>r.team===team));
  return {team,z:sumOf(results,r=>r.z),seconds:sumOf(results,r=>r.seconds)/sample.length};
 }):[];
 const best=Math.max(...ranks.filter(r=>r.team!==localTeam).map(r=>r.z));
 const timed=ranks.filter(r=>r.team===localTeam||r.z>=best-Math.abs(best)/10);
 for(const r of ranks){
  r.zr=1+ranks.filter(p=>p.z>r.z).length;
  if(timed.includes(r))r.tr=1+timed.filter(p=>p.seconds<r.seconds).length;
 }
 ranks.sort((a,b)=>a.zr-b.zr||a.team.localeCompare(b.team));
 return {cases,passed:passed.length,matched:sample.length,sample,ranks};
}
function makeGroups(cases,dims,coverage){
 const groups=new Map();
 for(const c of cases){
  const values=boardDims.map(([key])=>dims.has(key)?c.group[key]:null);
  const id=values.map(v=>v??'all').join('_');
  if(!groups.has(id))groups.set(id,{id,mode:values[0],bus:values[1],div:values[2],cases:[]});
  groups.get(id).cases.push(c);
 }
 return [...groups.values()].map(g=>({...g,...aggregateBoard(g.cases,coverage)}))
  .sort((a,b)=>(a.mode||'').localeCompare(b.mode||'')||(a.bus-b.bus)||(a.div||'').localeCompare(b.div||''));
}
const compactZ=new Intl.NumberFormat('en-US',{notation:'compact',maximumFractionDigits:2});
function compareRow(group,one,lookup){
 const rows=one?one.ranks:group.ranks,ours=rows.find(x=>x.team===localTeam);
 const peers=rows.filter(x=>x.team!==localTeam);
 const timed=rows.filter(x=>x.tr!=null);
 const best=peers[0],fast=timed.filter(x=>x.team!==localTeam).reduce((a,b)=>!a||b.tr<a.tr?b:a,null);
 const ref=one?lookup.get(one.id):null;
 const tied=(r,field)=>r?peers.filter(x=>x[field]===r[field]):[];
 const z=ours?.z??(ref?.scored?ref.z:null),elapsed=ours?.seconds;
 return {group,one,ref,ours,rows,timed,z,elapsed,best:best?.z,fast:fast?.seconds,
  topRivals:tied(best,'zr'),fastRivals:tied(fast,'tr'),id:one?one.id:group.id,
  gap:ours&&best?.z?100*(ours.z-best.z)/Math.abs(best.z):null,
  ratio:ours&&fast?fast.seconds/elapsed:null};
}
function scoreRank(r,metric){
 if(!r.ours)return '';
 const value=r.ours[metric],total=metric==='tr'?r.timed.length:r.rows.length;
 return '<small class="place '+(value===1?'first':'')+'">#'+value+' / '+total+'</small>';
}
function referenceValue(rivals,asTime,byCase){
 if(!rivals.length)return '—';
 const first=rivals[0];
 const primary=asTime?sec(first.seconds):byCase?num(first.z,2):compactZ.format(first.z);
 const label=asTime?(byCase?'Z':'Total Z'):(byCase?'Elapsed':'Mean');
 const secondary=asTime?compactZ.format(first.z):sec(first.seconds);
 const title=rivals.map(x=>x.team+' · '+num(x.z,2)+' · '+sec(x.seconds)).join('\n');
 const name=first.team+(rivals.length>1?' +'+(rivals.length-1):'');
 return '<b>'+primary+'</b><small title="'+esc(title)+'">'+esc(name)+'</small>'+
  '<small class="lb-other" title="'+esc(title)+'">'+label+' '+secondary+'</small>';
}
function imbalanceNote(sample){
 const n=sample.filter(c=>c.imbalance).length;
 return n?' · <strong class="lb-imbalance">'+n+' with imbalance</strong>':'';
}
function leaderboardLine(r){
 const g=r.group,sc=r.one;
 const title=groupLabel(g)+(sc?' <em>/</em> '+sc.sc:'');
 const status=sc?esc(r.ref.status):(g.matched===g.passed?'':g.matched+' ranked · ')+g.passed+'/'+g.cases.length+' eligible'+imbalanceNote(g.sample);
 const ident='<span class="lb-id"><b>'+title+'</b><small>'+status+'</small></span>';
 const cell=(label,content,style='')=>'<span class="'+style+'" data-label="'+label+'">'+content+'</span>';
 const noRank=r.one?'—':'Unranked';
 const ours=val(r.z)?'<b title="'+num(r.z,2)+'">'+(sc?num(r.z,2):compactZ.format(r.z))+'</b>'+(r.ours?scoreRank(r,'zr'):'<small>Unranked</small>'):noRank;
 const gapText=val(r.gap)?pct(r.gap):'—';
 const timeText=val(r.ratio)?num(r.ratio,2)+'×':'—';
 return '<button class="lb-line" data-rank="'+r.id+'">'+ident+
   cell('Surge Z',ours,'lb-own')+cell('Top rival Z',referenceValue(r.topRivals,false,sc))+
   cell('Z gap',gapText,val(r.gap)?r.gap>=0?'up':'down':'')+
   cell('Surge elapsed',r.ours?'<b>'+sec(r.elapsed)+'</b>'+scoreRank(r,'tr'):'—','lb-own')+
   cell('Fastest rival',referenceValue(r.fastRivals,true,sc))+
   cell('Fastest ÷ ours',timeText,val(r.ratio)?r.ratio>=1?'up':'down':'')+
   '<span class="chev">'+arrow+'</span></button>';
}
function teamPanel(r,speed){
 const m=speed?'tr':'zr',time=r.one?'Elapsed':'Mean time',z=r.one?'Z score':'Total Z';
 const ranked=[...(speed?r.timed:r.rows)].sort((a,b)=>a[m]-b[m]||a.team.localeCompare(b.team));
 const show=ranked.filter((x,i)=>boardAll||i<5||x.team===localTeam);
 const rows=show.map((x,i)=>{
  const value='<span>'+num(x.z,2)+'</span>',seconds='<span>'+sec(x.seconds)+'</span>';
  const jump=i>0&&ranked.indexOf(x)>i;
  return '<div class="lb-team '+(x.team===localTeam?'mine ':'')+(jump?'separated':'')+'"><span>'+x[m]+'</span><span>'+esc(x.team)+'</span>'+(speed?seconds+value:value+seconds)+'</div>';
 }).join('');
 return '<section><h3>'+(speed?(r.one?'Lowest elapsed time':'Lowest mean time · within 10% of top rival Z'):'Highest Z score')+'</h3><div class="lb-team lb-key"><span>#</span><span>Team</span><span>'+(speed?time:z)+'</span><span>'+(speed?z:time)+'</span></div>'+rows+'</section>';
}
function boardControls(){
 const choice=(id,label,on)=>'<button data-lb="'+id+'" aria-pressed="'+on+'">'+label+'</button>';
 const filters=choice('whole','Whole board',boardView==='whole')+
  boardDims.map(([key,label])=>choice(key,label,boardBy.has(key))).join('')+
  choice('cases','By case',boardView==='cases');
 const coverage='<label class="lb-coverage">Rival coverage <select class="select" id="lbCoverage">'+
  [100,99,95,90,80].map(n=>'<option value="'+n+'" '+(n===boardCoverage?'selected':'')+'>'+(n===100?'100%': '≥ '+n+'%')+'</option>').join('')+'</select></label>';
 return '<div class="lb-controls"><span>Group by</span><div class="lb-choices" role="group" aria-label="Group by">'+filters+'</div>'+
  '<small>Combine any of the three dimensions.</small>'+(boardView==='cases'?'':coverage)+'</div>';
}
function peerComparisons(cases){
 const peers=new Map();
 for(const c of cases){
  if(!c.ok)continue;
  const ours=c.ranks.find(r=>r.team===localTeam);
  for(const r of c.ranks){
   if(r===ours)continue;
   if(!peers.has(r.team))peers.set(r.team,[]);
   peers.get(r.team).push({r,ours});
  }
 }
 return [...peers].map(([team,rows])=>{
  const n=rows.length,z=sumOf(rows,x=>x.r.z),ourZ=sumOf(rows,x=>x.ours.z);
  const seconds=sumOf(rows,x=>x.r.seconds)/n,ourTime=sumOf(rows,x=>x.ours.seconds)/n;
  return {team,n,z,ourZ,seconds,ourTime,gap:relativeZ(ourZ,z),ratio:seconds/ourTime};
 }).sort((a,b)=>b.n-a.n||a.team.localeCompare(b.team));
}
function peerPanel(peers){
 const line=(list,cls)=>'<div class="lb-peer '+cls+'">'+list.map(v=>'<span>'+v+'</span>').join('')+'</div>';
 const title=['Rival','Shared','Surge Z','Rival Z','Our gap','Our mean','Their mean','Speedup'];
 return '<div class="lb-pairs"><button data-lb="peers" aria-expanded="'+boardPeers+'">'+
  (boardPeers?'− Hide':'+ Compare')+' all '+peers.length+' rivals on shared cases</button>'+
  (boardPeers?'<p>Each row uses the cases where both teams scored. A negative Z gap means Surge scored lower. Speedup divides their mean time by ours.</p>'+
  line(title,'lb-key')+peers.map(x=>line([esc(x.team),x.n,compactZ.format(x.ourZ),compactZ.format(x.z),pct(x.gap),sec(x.ourTime),sec(x.seconds),num(x.ratio,2)+'×'].map((v,i)=>'<small>'+title[i]+'</small>'+v),'')).join(''):'')+'</div>';
}
function scopeComparison(r,lookup){
 const g=r.group,peers=peerComparisons(g.cases);
 const yongRank=r.rows.find(x=>x.team==='YongOptimization');
 const yong=yongRank?{n:g.matched,seconds:yongRank.seconds,ourTime:r.elapsed,ratio:yongRank.seconds/r.elapsed}
  :peers.find(x=>x.team==='YongOptimization');
 const winners=g.sample.map(c=>lookup.get(c.id)?.lead);
 const total=winners.length&&winners.every(val)?sumOf(winners,x=>+x):null;
 const gap=relativeZ(r.z,total);
 const size=g.passed+' eligible out of '+g.cases.length+' finished';
 const info=boardCoverage===100?'Teams must cover every eligible case.':'Teams qualify on coverage of eligible cases. Scores and times use their intersection.';
 const title='<div class="lb-caption"><b>'+groupLabel(g)+'</b><span>'+size+' · <strong>'+g.matched+' ranked cases</strong>'+imbalanceNote(g.sample)+' · '+r.rows.length+' teams</span></div>';
 const meta='<div class="lb-explain">'+info+' Speed ranks include Surge and rivals within 10% of the highest rival total Z.</div>';
 if(!r.ours)return title+'<p class="lb-explain">'+(g.passed?'No cases shared by the selected field. Increase rival coverage.':'No eligible scores in this selection.')+'</p>'+(peers.length?peerPanel(peers):'');
 const card=(label,main,detail,cls='')=>'<div class="lb-stat '+cls+'"><span>'+label+'</span><b>'+main+'</b><small>'+detail+'</small></div>';
 const rank=(pos,n)=>n>1?'#'+pos+' of '+n:'Only entry';
 const zRank=rank(r.ours.zr,r.rows.length),tRank=rank(r.ours.tr,r.timed.length);
 const stats='<div class="lb-stats">'+
  card('Surge / Xepa · total Z',compactZ.format(r.z),zRank+(r.topRivals.length?' · '+pct(r.gap)+' vs '+esc(r.topRivals[0].team):''),'primary')+
  card('Case winners · total Z',val(total)?compactZ.format(total):'—',val(gap)?pct(gap)+' vs published winners':'Published winning objectives')+
  card('Surge / Xepa · mean time',sec(r.elapsed),tRank+(r.fastRivals.length?' · '+num(r.ratio,2)+'× vs '+esc(r.fastRivals[0].team):''),'primary')+
  card('YongOptimization · head to head',yong?sec(yong.seconds):'—',yong?'Surge '+sec(yong.ourTime)+' · '+num(yong.ratio,2)+'× on '+yong.n+' shared':'No shared cases')+'</div>';
 const tableHead=['Z rank','Team','Total Z','Gap to first','Time rank','Mean elapsed'];
 const headings=tableHead.map((v,i)=>i===2||i===5?'<button data-lb="'+(i===5?'bytime':'byscore')+'" aria-pressed="'+(boardTime===(i===5))+'">'+v+(boardTime===(i===5)?i===5?' ↑':' ↓':'')+'</button>':v);
 const ordered=boardTime?[...r.rows].sort((a,b)=>(a.tr??Infinity)-(b.tr??Infinity)||a.zr-b.zr):r.rows;
 const row=(cells,cls='')=>'<div class="lb-rank '+cls+'">'+cells.map((x,i)=>'<span data-label="'+tableHead[i]+'">'+x+'</span>').join('')+'</div>';
 const body=ordered.map(x=>row(['#'+x.zr,esc(x.team),num(x.z,2),x.zr===1?'Leader':pct(relativeZ(x.z,r.rows[0].z)),
  x.tr?'#'+x.tr:'—',sec(x.seconds)],x===r.ours?'mine':'')).join('');
 return title+stats+'<section class="lb-ranks" aria-label="Ranked teams">'+row(headings,'lb-key')+body+'</section>'+meta+(peers.length?peerPanel(peers):'');
}
function renderBoard(track,bus){
 const division=$('division').value||'all';
 const groups=(D.boards||[]).filter(g=>(track==='All'||g.mode===track)&&(bus==='all'||g.bus==bus)&&(division==='all'||division===g.div));
 const lookup=new Map(records.map(r=>[r.id,r]));
 const query=boardView==='cases'?$('query').value.toLowerCase().trim().replace(/(\d),(?=\d{3})/g,'$1').split(/[^a-z0-9]+/).filter(Boolean):[];
 const cases=groups.flatMap(g=>g.cases.filter(c=>{
  const words=[g.mode.toLowerCase(),String(g.bus),g.div.toLowerCase(),String(c.sc),c.id.split('_')[0].toLowerCase()];
  return query.every(token=>words.includes(token));
 }).map(c=>({...c,group:g})));
 const whole={...aggregateBoard(cases,boardCoverage),mode:track==='All'?null:track,bus:bus==='all'?null:+bus,div:division==='all'?null:division};
 const grouped=boardView==='groups'?makeGroups(cases,boardBy,boardCoverage):[];
 const active=grouped.find(g=>g.id===boardFocus);
 const one=cases.find(c=>c.id===boardFocus);
 const showCases=boardView==='cases'||!!active;
 const scope=active||whole;
 const current=one?[one]:scope.cases;
 const passed=one?Number(one.ok):scope.passed;
 $('count').textContent=passed+' eligible / '+current.length+' finished';
 $('clear').hidden=track==='All'&&bus==='all'&&division==='all'&&!boardSort&&!boardFocus&&boardView==='whole'&&boardCoverage===100;
 $('pager').hidden=true;
 $('note').innerHTML='';
 $('foot').innerHTML='Rankings include evaluator-feasible results with elapsed time, including penalized scores. Physical imbalances remain flagged in Results. Total Z sums raw objectives. Case winners use the published first-place entry per case. Mean time weights each case equally and includes export. Hardware differs. &nbsp; <a href="Leaderboard-rollups.csv">All groupings CSV</a> · <a href="Network-leaderboard.csv">Network ranks CSV</a> · <a href="Case-leaders.csv">Case leaders CSV</a> · <a href="Method.md">Method</a>';
 let header=boardControls();
 if(!cases.length){$('rows').innerHTML=header+'<div class="empty">No finished cases match these filters.</div>';tick();return}
 if(active||one){
  header+='<div class="lb-path"><button data-lb="back">‹ '+(boardParent?'Group':boardView==='cases'?'Cases':'Groups')+'</button>';
  if(one){
   const focus=compareRow(one.group,one,lookup);
   header+='<b>'+groupLabel(one.group)+' <em>/</em> Scenario '+one.sc+'</b>'+
    (focus.rows.length>5?'<button class="lb-all" data-lb="expand">'+(boardAll?'Top 5 + Surge':'All '+focus.rows.length+' teams')+'</button>':'')+'</div>';
   header+='<div class="lb-explain">'+esc(focus.ref.status)+(focus.ref.check?.display==='passed'?' · Verified rerun':'')+' · '+
    (focus.ours?(one.imbalance?'Evaluator accepted the penalized score. Physical balance failed.':'Surge/Xepa ranked on both measures.'):'Surge/Xepa excluded from rankings.'+(val(focus.z)?' Penalized Z '+num(focus.z,2)+'.':''))+
    ' <button data-lb="run" data-id="'+one.id+'">Run details ↗</button></div>';
   if(focus.rows.length)header+='<div class="lb-panels">'+teamPanel(focus,false)+teamPanel(focus,true)+'</div>';
   $('rows').innerHTML=header;tick();return;
  }
  header+='</div>';
 }
 if(boardView==='whole'||active){
  header+=scopeComparison(compareRow(scope,null,lookup),lookup);
  if(!active){$('rows').innerHTML=header;tick();return}
 }
 const rows=showCases?current.map(c=>compareRow(c.group,c,lookup)):grouped.map(g=>compareRow(g,null,lookup));
 const matched=rows.filter(r=>r.ours&&r.rows.length>1);
 const count=field=>matched.filter(r=>r.ours[field]===1).length,rankedCount=matched.length;
 const label=showCases?'cases':'groups';
 let sub='<div class="lb-split"><b>'+rows.length+' '+label+'</b>'+
  (rankedCount?'<div>Surge/Xepa first &nbsp; <b>'+count('zr')+' / '+rankedCount+'</b> by Z &nbsp; · &nbsp; <b>'+count('tr')+' / '+rankedCount+'</b> by time</div>':'')+'</div>';
 sub+='<div class="lb-explain">'+(showCases?'Each case shows its highest Z and fastest feasible time. Select a row for team rankings and run details.':'Select a group for team standings and individual cases. Times include rivals within 10% of the highest rival total Z. Each group uses its own shared cases.')+' A ratio above 1× means Surge was faster.</div>';
 const sortOpts=[['','Network order'],['z','Highest Surge Z'],['best','Highest rival Z'],['elapsed','Lowest Surge time'],['fast','Lowest rival time'],['ratio','Biggest speedup'],['gap','Best Z gap']];
 const mobileSort='<select class="select lb-sort" id="lbSort" aria-label="Sort leaderboard">'+sortOpts.map(([k,title])=>'<option value="'+k+'" '+(k===boardSort?'selected':'')+'>'+title+'</option>').join('')+'</select>';
 const metric=showCases?'Z':'total Z';
 const headers=[['',showCases?'Case':'Group'],['z','Surge '+metric],['best',showCases?'Top rival Z':'Top rival total Z'],['gap','Z gap'],['elapsed',showCases?'Surge time':'Surge mean'],['fast',showCases?'Fastest rival':'Fastest rival mean'],['ratio','Rival ÷ us']];
 if(boardSort)rows.sort((a,b)=>{
  const x=a[boardSort],y=b[boardSort];
  return !val(x)?(!val(y)?0:1):!val(y)?-1:boardDir*(x-y);
 });
 else if(!showCases)rows.sort((a,b)=>Number(!a.ours)-Number(!b.ours));
 const heads=headers.map(([key,title])=>'<button data-order="'+key+'">'+title+(boardSort===key&&key?(boardDir===1?' ↑':' ↓'):'')+'</button>').join('');
 const pages=Math.max(1,Math.ceil(rows.length/limit));
 page=Math.min(page,pages-1);
 const start=page*limit;
 const body=rows.slice(start,start+limit).map(leaderboardLine).join('');
 $('rows').innerHTML=header+sub+mobileSort+(body?'<div class="lb-line lb-head">'+heads+'<span></span></div>'+body:'<div class="empty">No finished cases match these filters.</div>');
 $('pager').hidden=pages===1;
 $('pager').innerHTML='<span>'+ (start+1)+'–'+Math.min(start+limit,rows.length)+' of '+rows.length+' '+label+'</span><div class="flex"><button data-step="-1" '+(!page?'disabled':'')+'>‹ Prev</button><span>'+(page+1)+' / '+pages+'</span><button data-step="1" '+(page+1>=pages?'disabled':'')+'>Next ›</button></div>';
 tick();
}
