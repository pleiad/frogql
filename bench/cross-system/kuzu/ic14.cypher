// Cypher translation of bench/ldbc-queries/ic14.toml for Kuzu.
//
// Source-of-truth: bench/ldbc-queries/ic14.toml. Trusted connection
// paths (v1): every shortest knows-path between two persons, weighted
// by the replies exchanged along it: 1.0 per comment by one endpoint
// of a step replying to a post by the other, 0.5 per comment replying
// to a comment, both directions.
//
// Kuzu-specific divergences (see DIVERGENCES.md):
//   - `ALL SHORTEST (p1)~[:knows]~*(p2)` → `-[:knows* ALL SHORTEST 1..30]-`
//     (undirected; knows is stored once per pair, in the CSV direction).
//   - The toml sums over every knows-adjacent ordered pair of persons
//     on the path. On a shortest path only consecutive persons can know
//     each other, so this walks consecutive pairs (lists are 1-indexed)
//     and counts both directions of each. A list element cannot be
//     bound as a node pattern, so each pair is re-matched by id.
//   - Each VALUE { OPTIONAL MATCH ... RETURN COUNT(c) * w } → a
//     COUNT { MATCH ... } subquery per direction; `GROUP BY path` →
//     grouping by the path's id list, which names the path.
//   - `[n IN NODES(path) | n.id]` → `list_transform(nodes(p), n -> n.id)`.
MATCH p = (p1:Person {id: $person1Id})-[:knows* ALL SHORTEST 1..30]-(p2:Person {id: $person2Id})
WITH list_transform(nodes(p), n -> n.id) AS ids
UNWIND range(1, size(ids) - 1) AS i
WITH ids, ids[i] AS aid, ids[i + 1] AS bid
MATCH (a:Person), (b:Person) WHERE a.id = aid AND b.id = bid
WITH ids,
     COUNT { MATCH (a)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Post)-[:hasCreator]->(b) } AS ab1,
     COUNT { MATCH (b)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Post)-[:hasCreator]->(a) } AS ba1,
     COUNT { MATCH (a)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Comment)-[:hasCreator]->(b) } AS ab2,
     COUNT { MATCH (b)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Comment)-[:hasCreator]->(a) } AS ba2
RETURN ids AS personIdsInPath, sum(1.0 * (ab1 + ba1) + 0.5 * (ab2 + ba2)) AS pathWeight
ORDER BY pathWeight DESC
