import {verifyDirectBlock} from './evm-block-transactions.js';

// Only a verdict crosses back to the UI. Never send an exception with RPC
// data or a reconstructed signed envelope to the page.
self.onmessage=({data})=>{
  let valid=false;
  try{valid=verifyDirectBlock(data)===true;}
  catch{valid=false;}
  self.postMessage(valid);
};
