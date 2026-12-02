#!/usr/bin/env python3
"""LAB ONLY: fill the lab's regtest mempool in steps of independent txs, to
measure what walletv2's mempool scan costs per mempool txid."""
import base64, json, sys, time, urllib.error, urllib.request
AUTH = base64.b64encode(b"lab:lab").decode()
def rpc(method, *params, wallet=None):
    url = "http://10.77.0.1:18443" + (f"/wallet/{wallet}" if wallet else "")
    req = urllib.request.Request(url, json.dumps({"jsonrpc": "1.0", "id": 0, "method": method, "params": list(params)}).encode(),
                                 {"Authorization": "Basic " + AUTH, "Content-Type": "application/json"})
    try:
        r = json.load(urllib.request.urlopen(req, timeout=120))
    except urllib.error.HTTPError as e:
        r = json.load(e)
    if r.get("error"): raise RuntimeError(r["error"])
    return r["result"]
steps = [int(x) for x in sys.argv[1].split(",")]; hold = float(sys.argv[2])
wallets = rpc("listwallets"); w = wallets[0] if wallets else None
addr = rpc("getnewaddress", wallet=w)
need = steps[-1]
while len(rpc("listunspent", 1, 9999999, [], True, {"maximumAmount": 0.002}, wallet=w)) < need:
    rpc("sendmany", "", {rpc("getnewaddress", wallet=w): 0.001 for _ in range(500)}, wallet=w)
    rpc("generatetoaddress", 1, addr)
rpc("generatetoaddress", 1, addr)
utxos = rpc("listunspent", 1, 9999999, [], True, {"maximumAmount": 0.002}, wallet=w)
print(time.time(), "utxos", len(utxos), flush=True)
sent = 0
for s in steps:
    while sent < s:
        u = utxos[sent]
        raw = rpc("createrawtransaction", [{"txid": u["txid"], "vout": u["vout"]}], {addr: 0.0009})
        signed = rpc("signrawtransactionwithwallet", raw, wallet=w)["hex"]
        rpc("sendrawtransaction", signed)
        sent += 1
    print(time.time(), "mempool", json.dumps(rpc("getmempoolinfo")), flush=True)
    time.sleep(hold * 60)
print(time.time(), "done", flush=True)
