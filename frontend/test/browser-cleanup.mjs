import {writeFile} from 'node:fs/promises';
import path from 'node:path';
import {finished} from 'node:stream/promises';

async function within(task,ms,message){
  let timer;
  try{
    return await Promise.race([task,new Promise((_,reject)=>{
      timer=setTimeout(()=>reject(message instanceof Error?message:new Error(message)),ms);
    })]);
  }finally{clearTimeout(timer);}
}

// Attach before startup polling. A signal exit leaves exitCode null, and
// 'close' also waits for both log pipes, unlike the process 'exit' event.
export function watchHarness(child,log){
  let failure;
  const remember=error=>{failure??=error;};
  const closed=new Promise(resolve=>child.once('close',resolve));
  child.on('error',remember);
  log.on('error',remember);
  for(const stream of [child.stdout,child.stderr]){
    stream.on('error',remember);
    stream.pipe(log,{end:false});
  }
  const exited=()=>child.exitCode!==null || child.signalCode!==null;
  return {
    check(){
      if(failure)throw failure;
      if(exited())throw new Error('harness exit '+(child.signalCode??child.exitCode));
    },
    async stop(){
      try{
        if(child.pid && !exited())child.kill('SIGTERM');
        const force=setTimeout(()=>{
          if(child.pid && !exited())child.kill('SIGKILL');
        },4000);
        try{await within(closed,7000,'Router harness did not close');}
        finally{clearTimeout(force);}
      }finally{
        child.stdout.destroy();
        child.stderr.destroy();
        log.end();
        await within(finished(log),2000,'Router harness log did not flush');
      }
      if(failure)throw failure;
    }
  };
}

async function closeChromium(browser){
  if(!browser?.isConnected())return;
  const timeout=new Error('Chromium close timed out');
  try{await within(browser.close(),10000,timeout);}
  catch(error){
    // Playwright can finish disconnecting before close() finishes its own cleanup.
    if(error!==timeout || browser.isConnected())throw error;
  }
  if(browser.isConnected())throw new Error('Chromium is still connected');
}

async function closeHttp(server){
  if(!server.listening)return;
  const closed=new Promise((resolve,reject)=>server.close(error=>error?reject(error):resolve()));
  server.closeAllConnections();
  await within(closed,3000,'Playground HTTP server did not close');
}

export async function finishBrowserRun({report,output,browser,server,harness}){
  // Failure of any one operation must not prevent the others from running.
  const results=await Promise.allSettled([
    closeChromium(browser),closeHttp(server),harness.stop()
  ]);
  const errors=results.filter(r=>r.status==='rejected').map(r=>r.reason);
  if(errors.length){
    report.passed=false;
    report.cleanupFailures=['chromium','http','harness'].filter((_,i)=>results[i].status==='rejected');
  }
  try{await writeFile(path.join(output,'result.json'),JSON.stringify(report,null,2));}
  catch(error){errors.push(error);}
  if(errors.length){
    if(report.error)errors.unshift(new Error(report.error));
    throw new AggregateError(errors,'Browser run could not finish cleanly');
  }
}
