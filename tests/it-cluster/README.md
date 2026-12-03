# 集群集成测试(7.x / 8.x)

`crates/es-client/tests/it_cluster.rs` 用真实的 7.x 与 8.x 集群验证 Monitoring 的四个只读接口:
请求路径、权限、真实字段形状,以及 `_stats` + 每索引健康合并后的索引行。普通 `cargo test`
不会运行它,需要 feature `it-cluster` 和两个集群地址。

## 启动两个一次性集群

需要 Docker(Compose v2)。两个容器各 512 MB 堆,只把 HTTP 端口映射到本机。

```bash
docker compose -f tests/it-cluster/docker-compose.yml up -d --wait
```

| 集群 | 镜像 | 本机地址 |
|---|---|---|
| 7.x | `docker.elastic.co/elasticsearch/elasticsearch:7.17.29` | `http://127.0.0.1:9207` |
| 8.x | `docker.elastic.co/elasticsearch/elasticsearch:8.19.25` | `http://127.0.0.1:9208` |

`xpack.security.enabled=false`,所以测试不需要账号。8.x 另关了 HTTP TLS。

## 运行

```bash
ES_DECK_IT_7X_URL=http://127.0.0.1:9207 \
ES_DECK_IT_8X_URL=http://127.0.0.1:9208 \
cargo test -p es-client --features it-cluster --test it_cluster
```

测试会先删除、再创建索引 `es-deck-it-cluster`,写入一条文档,检查四个接口和合并结果,最后删除
该索引。**只对一次性集群使用**;如果连接到已有集群,请提供有建/删索引权限的账号,并确认索引名
不冲突:

```bash
ES_DECK_IT_8X_URL=http://127.0.0.1:9200 \
ES_DECK_IT_8X_USER=elastic ES_DECK_IT_8X_PASS=... \
cargo test -p es-client --features it-cluster --test it_cluster
```

两个地址都必须设置;缺少时测试直接失败,不会静默跳过。

## 停止

```bash
docker compose -f tests/it-cluster/docker-compose.yml down -v
```
