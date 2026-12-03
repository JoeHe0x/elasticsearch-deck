# Monitoring 响应 fixture

`7x/` 与 `8x/` 是单节点一次性集群的真实响应,由 `crates/es-client/tests/monitoring_fixtures.rs`
直接解析。它们不是手写的示例:字段名、数字类型和版本差异都来自实际返回。

## 采集

集群与版本:

- 7.x:`elasticsearch-7.17.29-darwin-aarch64` tarball,`discovery.type=single-node`,
  `xpack.security.enabled=false`,HTTP 端口 9201。
- 8.x:`elasticsearch-8.19.25-darwin-aarch64` tarball,单节点,HTTP 端口 9200。

先建两个测试索引再抓取,以便断言文档数、存储和分片数:

```bash
curl -u elastic:... -XPUT 'http://127.0.0.1:9200/it-cluster-a' \
  -H 'Content-Type: application/json' \
  -d '{"settings":{"number_of_shards":1,"number_of_replicas":0}}'
curl -u elastic:... -XPOST 'http://127.0.0.1:9200/it-cluster-a/_bulk?refresh=true' \
  -H 'Content-Type: application/x-ndjson' \
  --data-binary $'{"index":{}}\n{"name":"one","n":1}\n{"index":{}}\n{"name":"two","n":2}\n'
curl -u elastic:... -XPUT 'http://127.0.0.1:9200/it-cluster-b' \
  -H 'Content-Type: application/json' \
  -d '{"settings":{"number_of_shards":2,"number_of_replicas":0}}'
```

四个轮询接口与 `es-client` 的请求构造一一对应:

```bash
curl -u elastic:... 'http://127.0.0.1:9200/_cluster/health'
curl -u elastic:... 'http://127.0.0.1:9200/_nodes/stats/os,jvm,fs,indices,thread_pool'
curl -u elastic:... 'http://127.0.0.1:9200/_stats/docs,store,indexing,search,merge,refresh,flush,segments'
curl -u elastic:... 'http://127.0.0.1:9200/_cluster/health?level=indices&filter_path=indices'
```

分片详情按需请求,不在轮询里:

```bash
curl -u elastic:... 'http://127.0.0.1:9200/_cluster/health/<index>?level=shards&filter_path=indices'
curl -u elastic:... 'http://127.0.0.1:9200/<index>/_stats?level=shards'
```

## 脱敏

提交前用采集脚本做了以下替换,原始响应没有入库:

- `cluster_name` 改为 `es-deck-it`;节点 id 与名字改为 `it-node-1`;
- `transport_address` / `host` / `ip` 改为 `127.0.0.1`;
- `fs.data` 的 `path` / `mount` / `type` 改为容器里的通用值;
- `_stats` 与每索引健康只保留 `it-cluster-a`、`it-cluster-b` 两个索引;
- `health.json` 的集群级计数未改,因此它包含采集时集群上的其他系统索引。

fixture 里不应出现用户主机名、安装路径、集群地址或业务数据。替换脚本没有入库,因为它依赖
采集机的路径;需要重抓时按上面的命令重新生成并按同样的规则替换。
