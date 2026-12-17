export class Camera{static __wrap(ptr){const obj=Object.create(Camera.prototype);obj.__wbg_ptr=ptr;CameraFinalization.register(obj,obj.__wbg_ptr,obj);return obj;}
__destroy_into_raw(){const ptr=this.__wbg_ptr;this.__wbg_ptr=0;CameraFinalization.unregister(this);return ptr;}
free(){const ptr=this.__destroy_into_raw();wasm.__wbg_camera_free(ptr,0);}
advance(now,orbit){const ret=wasm.camera_advance(this.__wbg_ptr,now,orbit);return ret!==0;}
cancel(){wasm.camera_cancel(this.__wbg_ptr);}
static create(lat,lon,dist){const ret=wasm.camera_create(lat,lon,dist);return Camera.__wrap(ret);}
distance(){const ret=wasm.camera_distance(this.__wbg_ptr);return ret;}
drag(dx,dy){wasm.camera_drag(this.__wbg_ptr,dx,dy);}
fly(lat,lon,dist,now,immediate){wasm.camera_fly(this.__wbg_ptr,lat,lon,dist,now,immediate);}
latitude(){const ret=wasm.camera_latitude(this.__wbg_ptr);return ret;}
longitude(){const ret=wasm.camera_longitude(this.__wbg_ptr);return ret;}
pan(lat,lon){wasm.camera_pan(this.__wbg_ptr,lat,lon);}
wheel(delta){wasm.camera_wheel(this.__wbg_ptr,delta);}
zoom(factor){wasm.camera_zoom(this.__wbg_ptr,factor);}}
if(Symbol.dispose)Camera.prototype[Symbol.dispose]=Camera.prototype.free;export class FiberGraph{static __wrap(ptr){const obj=Object.create(FiberGraph.prototype);obj.__wbg_ptr=ptr;FiberGraphFinalization.register(obj,obj.__wbg_ptr,obj);return obj;}
__destroy_into_raw(){const ptr=this.__wbg_ptr;this.__wbg_ptr=0;FiberGraphFinalization.unregister(this);return ptr;}
free(){const ptr=this.__destroy_into_raw();wasm.__wbg_fibergraph_free(ptr,0);}
lines(){const ret=wasm.fibergraph_lines(this.__wbg_ptr);var v1=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);return v1;}
static parse(data){const ptr0=passArray8ToWasm0(data,wasm.__wbindgen_malloc);const len0=WASM_VECTOR_LEN;const ret=wasm.fibergraph_parse(ptr0,len0);return ret===0?undefined:FiberGraph.__wrap(ret);}
route(lat,lon){const ret=wasm.fibergraph_route(this.__wbg_ptr,lat,lon);return ret===0?undefined:FiberRoute.__wrap(ret);}
set_home(lat,lon){const ret=wasm.fibergraph_set_home(this.__wbg_ptr,lat,lon);return ret!==0;}
vertices(){const ret=wasm.fibergraph_vertices(this.__wbg_ptr);let v1;if(ret[0]!==0){v1=getArrayF32FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*4,4);}
return v1;}}
if(Symbol.dispose)FiberGraph.prototype[Symbol.dispose]=FiberGraph.prototype.free;export class FiberRoute{static __wrap(ptr){const obj=Object.create(FiberRoute.prototype);obj.__wbg_ptr=ptr;FiberRouteFinalization.register(obj,obj.__wbg_ptr,obj);return obj;}
__destroy_into_raw(){const ptr=this.__wbg_ptr;this.__wbg_ptr=0;FiberRouteFinalization.unregister(this);return ptr;}
free(){const ptr=this.__destroy_into_raw();wasm.__wbg_fiberroute_free(ptr,0);}
cables(){let deferred1_0;let deferred1_1;try{const ret=wasm.fiberroute_cables(this.__wbg_ptr);deferred1_0=ret[0];deferred1_1=ret[1];return getStringFromWasm0(ret[0],ret[1]);}finally{wasm.__wbindgen_free(deferred1_0,deferred1_1,1);}}
coordinates(){const ret=wasm.fiberroute_coordinates(this.__wbg_ptr);var v1=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);return v1;}
landings(){let deferred1_0;let deferred1_1;try{const ret=wasm.fiberroute_landings(this.__wbg_ptr);deferred1_0=ret[0];deferred1_1=ret[1];return getStringFromWasm0(ret[0],ret[1]);}finally{wasm.__wbindgen_free(deferred1_0,deferred1_1,1);}}
take_junctions(){const ret=wasm.fiberroute_take_junctions(this.__wbg_ptr);var v1=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);return v1;}
take_lengths(){const ret=wasm.fiberroute_take_lengths(this.__wbg_ptr);var v1=getArrayF32FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*4,4);return v1;}
take_vertices(){const ret=wasm.fiberroute_take_vertices(this.__wbg_ptr);var v1=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);return v1;}
get overland_km(){const ret=wasm.__wbg_get_fiberroute_overland_km(this.__wbg_ptr);return ret>>>0;}
get subsea_km(){const ret=wasm.__wbg_get_fiberroute_subsea_km(this.__wbg_ptr);return ret>>>0;}
get total_length(){const ret=wasm.__wbg_get_fiberroute_total_length(this.__wbg_ptr);return ret;}
set overland_km(arg0){wasm.__wbg_set_fiberroute_overland_km(this.__wbg_ptr,arg0);}
set subsea_km(arg0){wasm.__wbg_set_fiberroute_subsea_km(this.__wbg_ptr,arg0);}
set total_length(arg0){wasm.__wbg_set_fiberroute_total_length(this.__wbg_ptr,arg0);}}
if(Symbol.dispose)FiberRoute.prototype[Symbol.dispose]=FiberRoute.prototype.free;export function geo_step(op,a,b,c,d,e,f,g,h,k){const ret=wasm.geo_step(op,a,b,c,d,e,f,g,h,k);var v1=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);return v1;}
export function geo_tables(){let deferred1_0;let deferred1_1;try{const ret=wasm.geo_tables();deferred1_0=ret[0];deferred1_1=ret[1];return getStringFromWasm0(ret[0],ret[1]);}finally{wasm.__wbindgen_free(deferred1_0,deferred1_1,1);}}
export function map_lines(data,borders){const val2=+borders;const ptr0=passArray8ToWasm0(data,wasm.__wbindgen_malloc);const len0=WASM_VECTOR_LEN;const ret=wasm.map_lines(ptr0,len0,val2);let v3;if(ret[0]!==0){v3=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);}
return v3;}
export function unproject(nx,ny){const ret=wasm.unproject(nx,ny);let v1;if(ret[0]!==0){v1=getArrayF64FromWasm0(ret[0],ret[1]).slice();wasm.__wbindgen_free(ret[0],ret[1]*8,8);}
return v1;}
function __wbg_get_imports(){const import0={__proto__:null,__wbg___wbindgen_throw_4c88d8bf264fd984:function(arg0,arg1){throw new Error(getStringFromWasm0(arg0,arg1));},__wbindgen_init_externref_table:function(){const table=wasm.__wbindgen_externrefs;table.set(0,undefined);table.set(1024,undefined);table.set(1025,null);table.set(1026,true);table.set(1027,false);},};return{__proto__:null,"./monarr_globe_bg.js":import0,};}
const CameraFinalization=(typeof FinalizationRegistry==='undefined')?{register:()=>{},unregister:()=>{}}:new FinalizationRegistry(ptr=>wasm.__wbg_camera_free(ptr,1));const FiberGraphFinalization=(typeof FinalizationRegistry==='undefined')?{register:()=>{},unregister:()=>{}}:new FinalizationRegistry(ptr=>wasm.__wbg_fibergraph_free(ptr,1));const FiberRouteFinalization=(typeof FinalizationRegistry==='undefined')?{register:()=>{},unregister:()=>{}}:new FinalizationRegistry(ptr=>wasm.__wbg_fiberroute_free(ptr,1));function getArrayF32FromWasm0(ptr,len){ptr=ptr>>>0;return getFloat32ArrayMemory0().subarray(ptr/4,ptr/4+len);}
function getArrayF64FromWasm0(ptr,len){ptr=ptr>>>0;return getFloat64ArrayMemory0().subarray(ptr/8,ptr/8+len);}
let cachedFloat32ArrayMemory0=null;function getFloat32ArrayMemory0(){if(cachedFloat32ArrayMemory0===null||cachedFloat32ArrayMemory0.byteLength===0){cachedFloat32ArrayMemory0=new Float32Array(wasm.memory.buffer);}
return cachedFloat32ArrayMemory0;}
let cachedFloat64ArrayMemory0=null;function getFloat64ArrayMemory0(){if(cachedFloat64ArrayMemory0===null||cachedFloat64ArrayMemory0.byteLength===0){cachedFloat64ArrayMemory0=new Float64Array(wasm.memory.buffer);}
return cachedFloat64ArrayMemory0;}
function getStringFromWasm0(ptr,len){ptr=ptr>>>0;return decodeText(getUint8ArrayMemory0().subarray(ptr,ptr+len));}
let cachedUint8ArrayMemory0=null;function getUint8ArrayMemory0(){if(cachedUint8ArrayMemory0===null||cachedUint8ArrayMemory0.byteLength===0){cachedUint8ArrayMemory0=new Uint8Array(wasm.memory.buffer);}
return cachedUint8ArrayMemory0;}
function passArray8ToWasm0(arg,malloc){const ptr=malloc(arg.length*1,1)>>>0;getUint8ArrayMemory0().set(arg,ptr/1);WASM_VECTOR_LEN=arg.length;return ptr;}
let cachedTextDecoder=new TextDecoder('utf-8',{ignoreBOM:true});cachedTextDecoder.decode();const MAX_SAFARI_DECODE_BYTES=2146435072;let numBytesDecoded=0;function decodeText(bytes){numBytesDecoded+=bytes.length;if(numBytesDecoded>=MAX_SAFARI_DECODE_BYTES){cachedTextDecoder=new TextDecoder('utf-8',{ignoreBOM:true});cachedTextDecoder.decode();numBytesDecoded=bytes.length;}
return cachedTextDecoder.decode(bytes);}
let WASM_VECTOR_LEN=0;let wasmModule,wasmInstance,wasm;function __wbg_finalize_init(instance,module){wasmInstance=instance;wasm=instance.exports;wasmModule=module;cachedFloat32ArrayMemory0=null;cachedFloat64ArrayMemory0=null;cachedUint8ArrayMemory0=null;wasm.__wbindgen_start();return wasm;}
async function __wbg_load(module,imports){if(typeof Response==='function'&&module instanceof Response){if(!module.ok){throw new Error(`failed to fetch Wasm: ${module.status} ${module.statusText} fetching '${module.url}'`);}
if(typeof WebAssembly.instantiateStreaming==='function'){try{return await WebAssembly.instantiateStreaming(module,imports);}catch(e){const validResponse=expectedResponseType(module.type);if(validResponse&&module.headers.get('Content-Type')!=='application/wasm'){console.warn("`WebAssembly.instantiateStreaming` failed because your server does not serve Wasm with `application/wasm` MIME type. Falling back to `WebAssembly.instantiate` which is slower. Original error:\n",e);}else{throw e;}}}
const bytes=await module.arrayBuffer();return await WebAssembly.instantiate(bytes,imports);}else{const instance=await WebAssembly.instantiate(module,imports);if(instance instanceof WebAssembly.Instance){return{instance,module};}else{return instance;}}
function expectedResponseType(type){switch(type){case'basic':case'cors':case'default':return true;}
return false;}}
function initSync(module){if(wasm!==undefined)return wasm;if(module!==undefined){if(Object.getPrototypeOf(module)===Object.prototype){({module}=module)}else{console.warn('using deprecated parameters for `initSync()`; pass a single object instead')}}
const imports=__wbg_get_imports();if(!(module instanceof WebAssembly.Module)){module=new WebAssembly.Module(module);}
const instance=new WebAssembly.Instance(module,imports);return __wbg_finalize_init(instance,module);}
let __wbg_init_promise;async function __wbg_init(module_or_path){if(wasm!==undefined)return wasm;if(__wbg_init_promise===undefined){__wbg_init_promise=__wbg_init_once(module_or_path);__wbg_init_promise.catch(()=>{__wbg_init_promise=undefined;});}
return __wbg_init_promise;}
async function __wbg_init_once(module_or_path){if(module_or_path!==undefined){if(Object.getPrototypeOf(module_or_path)===Object.prototype){({module_or_path}=module_or_path)}else{console.warn('using deprecated parameters for the initialization function; pass a single object instead')}}
const imports=__wbg_get_imports();if(typeof module_or_path==='string'||(typeof Request==='function'&&module_or_path instanceof Request)||(typeof URL==='function'&&module_or_path instanceof URL)){module_or_path=fetch(module_or_path);}
const{instance,module}=await __wbg_load(await module_or_path,imports);return __wbg_finalize_init(instance,module);}
export{initSync,__wbg_init as default};