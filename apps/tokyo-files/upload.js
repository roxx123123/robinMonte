'use strict';
const pick=document.querySelector('#pick'), drop=document.querySelector('#drop'), input=document.querySelector('#files'), out=document.querySelector('#drop output'), progress=document.querySelector('progress');
function send(file){
 return new Promise((resolve,reject)=>{
  if(file.size>512*1024*1024)return reject(Error('超过单个文件上限'));
  const x=new XMLHttpRequest();
  x.open('POST','/tokyo/upload');
  x.setRequestHeader('Content-Type','application/octet-stream');
  x.setRequestHeader('X-Upload-Name',encodeURIComponent(file.name));
  x.upload.onprogress=e=>{if(e.total)progress.value=e.loaded*100/e.total};
  x.onerror=()=>reject(Error('网络中断，请刷新列表核对后重试'));
  x.onload=()=>x.status===201?resolve(x.responseText):reject(Error(x.responseText.slice(0,120)||'上传失败 '+x.status));
  x.send(file);
 });
}
async function upload(files){
 if(pick.disabled||!files.length)return;
 pick.disabled=true;progress.hidden=false;
 let good=0,errors=[];
 for(const file of files){
  progress.value=0;out.textContent='正在上传 '+file.name;
  try{await send(file);good++}catch(e){errors.push(file.name+' '+e.message)}
 }
 progress.hidden=true;pick.disabled=false;input.value='';
 out.textContent='已上传 '+good+' 个文件。'+errors.join(' / ');
 try{
 const r=await fetch('/tokyo/',{cache:'no-store'});
 const list=new DOMParser().parseFromString(await r.text(),'text/html').querySelector('#received');
 if(!list)throw Error();
 document.querySelector('#received').replaceWith(list);
 }catch{out.textContent+=' 请刷新查看最新列表。'}
}
pick.onclick=()=>input.click();
input.onchange=()=>upload([...input.files]);
drop.ondragover=e=>{e.preventDefault();drop.classList.add('over')};
drop.ondragleave=()=>drop.classList.remove('over');
drop.ondrop=e=>{e.preventDefault();drop.classList.remove('over');upload([...e.dataTransfer.files])};

const editor=document.querySelector('#note'), saveNote=document.querySelector('#save-note');
const noteStatus=document.querySelector('#note-status'), noteList=document.querySelector('#notes');
const more=document.querySelector('#more-notes'), count=document.querySelector('#note-count');
let nonce='', cursor='', loading=false;
function updateEditor(){
 count.textContent=editor.value.length.toLocaleString('en-US')+' / 20,000';
 saveNote.disabled=editor.readOnly||!editor.value.trim();
}
editor.oninput=()=>{nonce='';noteStatus.textContent='';updateEditor()};
function addEntry(record,first=false){
 if(document.getElementById('entry-'+record.id))return;
 const entry=document.createElement('article'), head=document.createElement('header');
 const stamp=document.createElement('small'), copy=document.createElement('button'), text=document.createElement('pre');
 entry.className='entry';entry.id='entry-'+record.id;
 stamp.textContent=record.created+'  UTC+8';
 text.textContent=record.body;
 copy.type='button';copy.className='secondary';copy.textContent='复制';
 copy.onclick=async()=>{
  try{await navigator.clipboard.writeText(record.body);copy.textContent='已复制'}
  catch{copy.textContent='请手动复制'}
  setTimeout(()=>{copy.textContent='复制'},1800);
 };
 head.append(stamp,copy);entry.append(head,text);
 noteList.querySelector('p')?.remove();
 if(first)noteList.prepend(entry);else noteList.append(entry);
}
async function loadNotes(){
 if(loading)return;
 loading=true;more.disabled=true;
 try{
  const r=await fetch('/tokyo/notes'+(cursor?'?before='+cursor:''),{cache:'no-store'});
  if(!r.ok)throw Error();
  const page=await r.json();
  for(const item of page.notes){addEntry(item);cursor=item.id}
  const empty=noteList.querySelector('p');
  if(empty)empty.textContent='暂无文字记录';
  more.hidden=!page.more;more.textContent='加载更早记录';
 }catch{more.hidden=false;more.textContent='读取失败，点击重试';noteList.querySelector('p')?.remove()}
 finally{loading=false;more.disabled=false}
}
more.onclick=loadNotes;
saveNote.onclick=async()=>{
 if(saveNote.disabled)return;
 editor.readOnly=true;updateEditor();noteStatus.textContent='正在保存…';
 try{
  if(!nonce)nonce=Array.from(crypto.getRandomValues(new Uint8Array(16)),x=>x.toString(16).padStart(2,'0')).join('');
  const r=await fetch('/tokyo/notes',{method:'POST',headers:{'Content-Type':'text/plain;charset=UTF-8','X-Note-ID':nonce},body:editor.value});
  if(!r.ok){noteStatus.textContent=(await r.text()).slice(0,120)||'保存失败，请重试';return}
  const saved=await r.json();
  addEntry(saved,true);editor.value='';nonce='';noteStatus.textContent='已保存到东京服务器';
 }catch{noteStatus.textContent='未收到保存确认，可重试。'}
 finally{editor.readOnly=false;updateEditor()}
};
updateEditor();loadNotes();
