# Requisitos: banco key-value em Rust

30 de dez. de 2026

## Resumo

O projeto é um banco key-value persistente em Rust, construído do zero sobre uma LSM-tree e acessível por qualquer cliente Redis. Ele precisa provar uma frase: **serve cerca de 5 GB de dados dentro de um contêiner de 256 MB, sob carga sustentada, sem perder escrita confirmada.**

Load testing é requisito central, não a última etapa. O gerador de carga nasce junto com o servidor, e cada etapa seguinte só fecha com números de antes e depois.

O resultado final é um repositório com três entregas: o banco, a suíte de carga reproduzível com um comando e um relatório comparando memória, CPU e latência com Redis, Kvrocks e um banco em Go.

## Escopo

A versão 1 é um nó único que faz poucas operações muito bem.

| Entra | Fica de fora |
| --- | --- |
| `GET`, `SET`, `DEL` e `PING` via RESP | Listas, hashes, sets, Lua, pub/sub, transações |
| WAL, memtable, SSTables, bloom filter, compaction | Raft, replicação, sharding (viram outro projeto) |
| Gerador de carga próprio e suíte de comparação | TLS, autenticação, multiusuário |
| Métricas Prometheus e um dashboard Grafana | Interface web, operador de Kubernetes |
| Teste de crash automatizado | `SCAN`, TTL e compressão de blocos |

## Load testing

A suíte responde a três perguntas: quanta memória o banco usa, quanta CPU cada operação custa e o que acontece com a latência quando a carga aperta.

### O que cada comparação prova

Ganhar do Redis em memória não prova nada sobre Rust: o Redis mantém os dados na RAM, e este banco os mantém em disco. O relatório separa o ganho de arquitetura do ganho de implementação.

| Comparado com | O que é | O que o resultado permite dizer |
| --- | --- | --- |
| Redis com AOF | Dados em memória, escrito em C | Quanta RAM a arquitetura em disco economiza, e quanto custa em latência |
| [Kvrocks](https://github.com/apache/kvrocks) | Protocolo Redis sobre RocksDB | Quão perto o projeto chega de um motor maduro com a mesma arquitetura |
| [Pebble](https://www.cockroachlabs.com/blog/pebble-rocksdb-kv-store/) com servidor RESP fino | LSM em Go, inspirada no RocksDB | Diferença para uma LSM em runtime com garbage collector |

Mesmo contra o Pebble, a diferença mistura linguagem, algoritmo e maturidade. A conclusão honesta é “este banco gasta X a menos nesta carga”, nunca “Rust é X vezes melhor que Go”. Perder para o Kvrocks em vazão é esperado e deve aparecer no relatório.

### Metas

Os valores são hipóteses iniciais. As metas de CPU e latência são recalibradas uma vez, após a primeira medição completa, com a mudança registrada no repositório.

| ID | Meta | Medida |
| --- | --- | --- |
| M1 | \~5,3 GB de dados em contêiner de 256 MB, 1 hora de carga mista | Zero OOM e zero erro |
| M2 | Memória anônima estável | Pico ≤ 230 MB; crescimento ≤ 5% entre os minutos 15 e 60 |
| M3 | CPU por operação menor que a do Pebble | Mesma taxa, mesmo limite de memória |
| M4 | CPU por operação até 1,5× a do Kvrocks | Mesma taxa, mesmo limite de memória |
| M5 | Compaction sem travar o cliente | p99 durante compaction ≤ 3× o p99 sem ela |
| M6 | Group commit eficaz em `always` | Vazão com 64 clientes ≥ 5× a de 1 cliente |

### Cenários

O dataset padrão tem 10 milhões de chaves de 16 bytes com valores de 512 bytes. As proporções de A, B e C seguem o [YCSB](https://xinglin.github.io/keyvalue-workloads), com acesso zipfiano (poucas chaves concentram os acessos) e também uniforme.

| Cenário | Carga | O que revela |
| --- | --- | --- |
| Ingestão | 100% escrita até completar o dataset | Vazão de flush e compaction, amplificação de escrita |
| A: escrita pesada | 50% leitura, 50% atualização | Disputa entre cliente e compaction |
| B: leitura pesada | 95% leitura, 5% atualização | Eficiência do cache e do bloom filter |
| C: só leitura | 100% leitura | Custo puro do caminho de leitura |
| Chave ausente | 100% leitura de chaves inexistentes | Ganho do bloom filter, ligado e desligado |
| Escada de memória | Cenário B com limite de 1 GB, 512, 256 e 128 MB | Onde cada banco degrada ou morre |
| Rampa | Taxa crescente até saturar | Ponto em que a latência dispara |
| Resistência | Cenário A por 6 horas a 70% do máximo | Vazamento de memória e dívida de compaction |

A **escada de memória** é o gráfico principal do README: limite de RAM no eixo X, vazão no eixo Y, uma linha por banco. O Redis fica fora dela, porque o dataset inteiro não cabe nesses limites; ele roda à parte, com RAM suficiente.

### Gerador de carga

O projeto inclui um gerador próprio, em Rust, que envia em **taxa fixa** e mede a latência a partir do instante em que a requisição deveria ter saído. Um gerador que espera cada resposta antes de enviar a próxima para de medir justamente quando o servidor trava. Isso esconde os piores casos e se chama [coordinated omission](https://groups.google.com/g/mechanical-sympathy/c/icNZJejUHfE).

O [memtier\_benchmark](https://www.github.com/RedisLabs/memtier_benchmark) serve de conferência: a vazão medida pelos dois deve diferir menos de 10% no mesmo cenário.

### Métricas coletadas

| Recurso | Métrica | Fonte |
| --- | --- | --- |
| Memória | `anon` e `file` separados, mais o pico | [cgroup v2](https://docs.kernel.org/6.12/admin-guide/cgroup-v2.html): `memory.stat`, `memory.peak` |
| CPU | Microssegundos por operação | `cpu.stat` dividido pelas operações concluídas |
| Latência | p50, p99, p99,9 e máximo | Histograma do gerador |
| Disco | Bytes gravados por byte recebido; espaço ocupado por byte vivo | `io.stat` e tamanho do diretório |
| Vazão | Operações por segundo e por núcleo | Gerador |

O `anon` é a memória que o processo alocou; o `file` é page cache, que o kernel pode recuperar. Somar os dois num número só faria qualquer banco em disco parecer que usa todo o limite.

### Máquinas de teste

Os números oficiais saem da máquina local. A máquina na nuvem serve para desenvolver a suíte e comparar versões do próprio banco.

| Máquina | Uso | O que pode ser publicado |
| --- | --- | --- |
| Nuvem | Etapas iniciais: testes, crash test, ajustes da suíte | Nada como resultado final; só tendência entre versões, marcada como provisória |
| Local: Core Ultra 9, 32 GB de RAM | Metas M1 a M6 e o relatório da etapa 5 | Todos os números |

Cuidados na máquina local:

- O Core Ultra 9 mistura núcleos de desempenho e de eficiência. O servidor fica fixado em núcleos de desempenho, os mesmos para todos os bancos, e o gerador em outros.
- Governor de CPU em `performance`, com frequência e temperatura registradas. Queda de clock por calor invalida a execução.
- Cada banco roda em cgroup com limite próprio. Sem isso, os 32 GB virariam page cache e esconderiam o custo de ler do disco.
- A GPU não participa do teste.

Trocar de máquina zera a linha de base: resultados da nuvem e da máquina local nunca aparecem no mesmo gráfico.

### Regras de medição

1. Mesmo hardware, limite de CPU e de memória, dataset e política de `fsync` para todos os bancos.
2. Gerador em outra máquina ou, no mínimo, em núcleos separados do servidor.
3. Cinco execuções por cenário, com mediana, mínimo e máximo publicados.
4. Aquecimento de 5 minutos descartado e page cache limpo entre bancos.
5. Versões, configurações, kernel e modelo do disco gravados junto dos resultados brutos.
6. Concorrentes ajustados para o limite de memória do teste, com a configuração publicada. Comparar com o padrão de fábrica seria injusto.
7. Um comando, `make bench`, reproduz tudo e gera os gráficos.

No CI roda só uma versão curta, que barra regressão acima de 20% em CPU por operação. Runners compartilhados oscilam demais para gerar número publicável.

## Requisitos funcionais

| ID | Requisito | Aceite |
| --- | --- | --- |
| RF1 | Falar RESP2 com `GET`, `SET`, `DEL`, `PING`, com pipelining | `redis-cli` e memtier executam sem erro |
| RF2 | Aceitar chave de até 1 KB e valor de até 1 MB | Acima disso, erro RESP claro e conexão preservada |
| RF3 | Gravar no WAL com checksum antes de confirmar | Registro cortado no fim é descartado; os anteriores voltam |
| RF4 | Congelar a memtable cheia e gravar SSTable ordenada | O dataset ultrapassa a RAM do contêiner |
| RF5 | Ler da versão mais nova para a mais antiga | `GET` nunca devolve valor sobrescrito |
| RF6 | Representar `DEL` com tombstone | Chave apagada não volta após flush, compaction ou reinício |
| RF7 | Compactar em background, sem parar leituras | Disco estabiliza sob sobrescrita contínua |
| RF8 | Registrar as SSTables ativas em um manifest atômico | Queda no meio da compaction não perde nem duplica dados |
| RF9 | Frear escritas quando flush ou compaction atrasa | A memória para de crescer; a latência sobe, o processo não cai |
| RF10 | Expor métricas em `/metrics` | Dashboard mostra taxa, latência, memória e compaction ao vivo |

## Requisitos não funcionais

### Durabilidade

O modo de `fsync` é configurável, e cada resultado publicado diz qual foi usado.

| Modo | Quando confirma | O que pode perder |
| --- | --- | --- |
| `always` | Depois do `fsync`, agrupando clientes simultâneos (group commit) | Nada confirmado |
| `interval` | Depois do `write`, com `fsync` a cada 100 ms | Cerca de 100 ms em queda de energia ou do kernel; nada em `kill -9` |

O teste de crash executa 500 ciclos de `kill -9` durante escrita e compara o banco com um diário externo das confirmações. Ele não prova resistência a queda de energia, porque o page cache sobrevive ao processo. Essa parte exige simular falha no disco e fica como extra.

### Orçamento de memória

Toda memória grande tem teto configurado. Para 10 milhões de chaves de 16 bytes com valores de 512 bytes, a conta fecha em aproximadamente 223 MB:

| Componente | Cálculo | Teto |
| --- | --- | --- |
| Memtables | 2 × 32 MB (ativa + congelada) | 64 MB |
| Cache de blocos | Fixo | 64 MB |
| Índices esparsos | \~1,3 milhão de blocos de 4 KB × \~40 bytes | \~52 MB |
| Bloom filters | 10 bits × 10 milhões de chaves | \~13 MB |
| Conexões, compaction e runtime | Estimativa, a medir | 30 MB |

A folga até 256 MB é curta. Versões antigas ainda não compactadas aumentam índice e bloom, então o banco deve carregar esses blocos sob demanda pelo cache se o teto estourar.

### Qualidade

- `unsafe` proibido por padrão; cada exceção traz justificativa e benchmark
- Testes de propriedade comparam o banco com um `BTreeMap` em sequências aleatórias de operações, incluindo reinícios
- Fuzzing cobre o parser RESP e a leitura do WAL e da SSTable
- Bibliotecas prontas são aceitas para async, checksum e métricas; o motor de armazenamento e o parser RESP são próprios

## Arquitetura

O motor de armazenamento é uma biblioteca síncrona, sem dependência de rede. O servidor é uma camada fina por cima, o que permite medir cada parte isolada.

![Diagram: Toda escrita passa pelo WAL antes de chegar à memtable (caminhos de escrita e leitura do banco)](images/architecture.png)

+ RAM, com teto fixo
  + Memtable ativa · Mapa ordenado por chave · Até 32 MB
  + Memtable congelada · Só leitura, espera o flush · Até 32 MB
  + Bloom, índice e cache · Evitam leitura de disco · Cerca de 129 MB somados
+ Disco
  + WAL (highlighted) · Log com checksum · Apagado após o flush
  + SSTables novas · Imutáveis e ordenadas · Podem repetir chaves
  + SSTables compactadas · Merge em background · Descarta versões velhas
+ Servidor RESP (tokio)
+ Servidor RESP (tokio) → WAL: 1. registra e faz fsync
+ Servidor RESP (tokio) → Memtable ativa: 2. insere e confirma
+ Servidor RESP (tokio) → Bloom, índice e cache: leitura que não achou na memtable
+ Memtable ativa → Memtable congelada
+ Memtable congelada → SSTables novas: flush
+ SSTables compactadas → Bloom, índice e cache: blocos de 4 KB
+ SSTables novas → SSTables compactadas

A leitura consulta as memtables, depois as SSTables da mais nova para a mais antiga, e para na primeira resposta.

O workspace tem quatro crates:

| Crate | Responsabilidade |
| --- | --- |
| `engine` | WAL, memtable, SSTable, manifest, compaction, cache |
| `server` | RESP, conexões, group commit, métricas |
| `loadgen` | Gerador de taxa fixa e histogramas |
| `crashtest` | Ciclos de `kill -9` e verificação do diário |

Configurações que mudam o resultado do benchmark ficam em um único arquivo TOML:

```toml
memtable_mb = 32
block_cache_mb = 64
block_size_kb = 4
bloom_bits_per_key = 10
fsync = "always"        # ou "interval"
fsync_interval_ms = 100
compaction_threads = 1
```

## Etapas

O servidor RESP vem na etapa 2, antes das SSTables, para que toda otimização posterior tenha medição de carga.

| Etapa | Entrega | Pronta quando |
| --- | --- | --- |
| 1. Base durável | WAL, memtable, recuperação | O teste do registro cortado e 500 ciclos de `kill -9` passam |
| 2. Servidor e carga | RESP, group commit, `loadgen`, métricas | Cenários A, B e C rodam com dataset que cabe na RAM; M6 medida |
| 3. Dados em disco | SSTables, índice esparso, manifest | 5,3 GB carregados com 256 MB de limite, sem OOM |
| 4. Leitura e disco sob controle | Bloom filter, cache, compaction, freio de escrita | M1, M2 e M5 atingidas |
| 5. Relatório | Redis, Kvrocks e Pebble na mesma suíte | M3 e M4 medidas; `make bench` gera todos os gráficos |

Cada etapa termina com uma tag no Git e um arquivo em `bench/results/`. A sequência desses arquivos conta a evolução do projeto no README.

## Riscos

| Risco | Resposta |
| --- | --- |
| O ganho de CPU contra o Pebble não aparece | Publicar mesmo assim, com flamegraph explicando onde o tempo foi gasto |
| A suíte de benchmark cresce mais que o banco | Até a etapa 4, só os cenários A, B e C; concorrentes entram apenas na 5 |
| O disco limita tudo e esconde diferenças de CPU | Medir também com dataset que cabe no cache |
| Escopo crescer para Raft ou mais comandos | Fica fora até a etapa 5 ter relatório publicado |

## Decisões em aberto

- [ ] Qual o nome do projeto?
- [ ] Qual o modelo do disco da máquina local, e quanto espaço livre ele tem?
- [ ] Compaction começa por tamanho (mais simples, ocupa mais disco) ou por níveis (lê menos arquivos, regrava mais)?
- [ ] A memtable fica em `BTreeMap` com lock ou migra para skiplist concorrente? Decidir com o perfil da etapa 2.
