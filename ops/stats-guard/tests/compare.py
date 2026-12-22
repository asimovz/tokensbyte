"""Only for the isolated, loopback-only fixture; never use real authentication keys."""
import os
import base64, hashlib, hmac, json, math, sys, time, urllib.parse, urllib.request, urllib.error

assert __debug__, "run without -O"
lab_key = os.environ['TB_SYNTHETIC_TEST_KEY'].encode()
assert lab_key.startswith((b"synthetic-test-only-", b"local-lab-")) and len(lab_key) >= 32
port = int(sys.argv[1])
assert port in {39622,39623}
old = 39622
user = "lab-a"
admin = "lab-admin"
log = '/api/v1/logs'
batch = '/api/v1/users/consumption/stats_batch'
day = dict(start_date="2026-12-20T00:00:00+08:00", end_date="2026-12-20T23:59:59.999+08:00", per_page=3)
window = dict(start_date="2026-12-10T00:00:00+08:00", end_date="2026-12-21T23:59:59.999+08:00", per_page=3)
mixed = dict(start_date="2026-12-10T00:02:23+08:00", end_date="2026-12-20T10:47:11+08:00", per_page=3)
short = dict(start_date="2026-12-19T23:59:00+08:00", end_date="2026-12-20T00:00:59.999+08:00", per_page=3)

def token(sub):
    def enc(x):
        return base64.urlsafe_b64encode(json.dumps(x).encode()).rstrip(b'=')
    data=enc({'alg':'HS256','typ':'JWT'})+b'.'+enc(dict(username=sub, sub=sub, role='admin' if sub==admin else 'user', exp=int(time.time())+100))
    sig=hmac.new(lab_key, data, hashlib.sha256).digest()
    return (data+b'.'+base64.urlsafe_b64encode(sig).rstrip(b'=')).decode()

def request(p=port,who=admin,path=log,params=None,body=None,meta=True):
    h = {'Content-Type':'application/json'}
    if who: h['Authorization']='Bearer '+token(who)
    if meta: h['X-Stats-Meta']='1'
    suffix=('?'+urllib.parse.urlencode(params)) if params else ''
    req=urllib.request.Request(f"http://127.0.0.1:{p}"+path+suffix,headers=h,data=None if body is None else json.dumps(body).encode())
    try:
        with urllib.request.urlopen(req,timeout=68) as f:
            return f.status,json.load(f)
    except urllib.error.HTTPError as e:
        return e.code,e.read()[:256]

def check(p=port,**args):
    status,data=request(p,**args)
    assert status==200,(p,args,status,str(data)[:256])
    meta=data.pop('_stats_meta',None)
    if args.get("meta",True):
        assert meta and meta['state'] in {'fresh','cached'} and meta['exact_total'],(p,args,meta)
    else: assert meta is None
    return data

def equivalent(item,**args):
    if port!=old:
        before=check(old,**args)
        assert item.keys()==before.keys(), (item.keys(),before.keys())
        for k,v in before.items():
            if isinstance(v,float):
                assert math.isclose(item[k],v,rel_tol=1e-11,abs_tol=1e-9),(args,k,item[k],v)
            else:
                assert item[k]==v,(args,k,str(item[k])[:80],str(v)[:80])

def logs(params,who=admin,meta=True):
    options=dict(params=params,who=who,meta=meta)
    data=check(**options)
    equivalent(data,**options)
    assert data['total']==data['success_count']+data['fail_count'],params
    assert math.isclose(data['total_system_cost']+data['total_gift_cost'],data['total_cost'],abs_tol=1e-10)
    if who!=admin:
        for row in data['data']:
            assert not any(row.get(k) for k in ['channel_id','channel_name','channel_group_aid','billing_pid','yid','forward_eid','user_admin_remark'])
    return data

def run():
    for who in [None,'lab-off','nonexistent']:
        assert request(who=who,params=day)[0]==401
    assert request(who=user,path=batch,body={"user_ids":[user]})[0]==403
    for path in ['/api/v1/logs/export','/api/v1/channels','/v1/chat/completions']:
        assert request(path=path)[0]==404
    print('unauthenticated, disabled, unknown, non-admin batch, forbidden routes: PASS')
    whole=logs(day)
    assert (whole['total'],whole['success_count'])==(8642,5911)
    assert math.isclose(whole['total_cost'],132.7574621875,abs_tol=1e-10)
    assert math.isclose(whole['total_gift_cost'],11.54297275,abs_tol=1e-10)
    assert logs(day,meta=False)==whole
    assert logs(dict(day,action_type='聊天'))['total']==1993
    assert logs(dict(day,action_type='vision'))['total']==3325
    assert logs(short)['total']==13
    assert logs(window)['total']==103683
    assert logs(dict(day,start_date="2026-12-19T16:00:00Z",end_date="2026-12-19T16:59:59.999Z"))['total']==361
    assert logs(dict(day,start_date="2026-12-19T16:00:00Z",end_date="2026-12-19T17:00:00Z"))['total']==363
    assert logs(dict(day,start_date="2026-12-20",end_date="2026-12-20"))==whole
    print('exact counts, cost, gifts, 2xx/3xx, action groups, UTC+8 hour/day boundaries, metadata-off: PASS')
    for who,requested,must_see,n,details in [(user,None,user,3705,True),(user,'1002','lab-b',2469,True),(user,'1003',user,3705,True),('lab-c',None,'lab-c',1234,False),(admin,'1003','lab-c',1234,True),(admin,'unknown','unknown',1234,True)]:
        params=day if requested is None else dict(day,user_id=requested)
        r=logs(params,who)
        assert (r['total'],r['allow_details'])==(n,details),(who,requested,r['total'],r['allow_details'])
        assert all(row['user_id']==must_see for row in r['data'])
    print('user scope, authorized referral, denied unrelated user, redaction, admin-only levels: PASS')
    extra=[{}, {'action_type':'聊天'}, {'action_type':'视觉模型'}, {'action_type':'视觉'}, {'action_type':'图片'},
           {'action_type':'视频'}, {'action_type':'音频'}, {'action_type':'向量'}, {'action_type':'排序'}, {'action_type':'其他'},
           {'action_type':'does-not-exist'}, {'status':'success'}, {'status':'fail'}, {'status_code':0}, {'status_code':399},
           {'status_code':503}, {'error_only':1}, {'model':'model_C'}, {'channel_id':2}, {'user_group':'private'},
           {'channel_group_aid':'2102'}, {'token_kid':'2301'}, {'log_id':'log-hour-after'}, {'task_id':'tsk-88000'},
           {'search_keyword':'log-hour-before'}, {'uid':'1001'}, {'action_type':'聊天','status':'fail','page':2}]
    for base in [day,mixed,window]:
        for f in extra:
            logs(dict(base,**f))
    print(f'{len(extra)*3} action/status/identity/search filters on whole day, partial days and multi-day: PASS')
    args=dict(path=batch,body=dict(user_ids=[user,user,'lab-b'],start_date='2026-12-19',end_date='2026-12-20'))
    batch_result=check(**args)
    equivalent(batch_result,**args)
    assert set(batch_result)=={user,'lab-b'}
    print('batch historical summary: PASS')
    print(f'guard={port}, comparison_with_baseline={port!=old}')

if __name__=='__main__':
    run()
    if port == 39623:
        def measure(params,source=None,who=admin):
            begin=time.perf_counter()
            status,data=request(params=params,who=who)
            ms=round(1000*(time.perf_counter()-begin),1)
            assert status==200,(status,str(data)[:100])
            info=data['_stats_meta']
            print(info,ms,'ms',data['total'],flush=True)
            if source: assert info.get('source')==source,info
            return info,data
        first,data=measure(dict(window,start_date='2026-12-09',end_date='2026-12-22'),'day')
        for q,g in [(dict(day,action_type='聊天'),'day'),(dict(day,action_type='视觉'),'day'),
                    (dict(day,end_date='2026-12-20T00:59:59.999+08:00'),'hour'),
                    (dict(day,start_date='2026-12-18T09:00:00+08:00'),'day+hour')]:
            m,d=measure(q,g)
            assert m['state']=='cached' and m['as_of']==first['as_of']
            d.pop('_stats_meta')
            equivalent(d,params=q)
        m,d=measure(mixed,'day+hour')
        assert m['as_of']!=first['as_of']
        measure(dict(day,status_code=500),'direct')
        measure(day,'direct',user)
        print('mixed-window, day, hour, scope checks: PASS')
