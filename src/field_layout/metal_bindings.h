#ifndef BUILD_GRAPH_METAL_BINDINGS_H
#define BUILD_GRAPH_METAL_BINDINGS_H

enum CosmosBufferIndex {
    CosmosInputPoints,
    CosmosOutputPoints,
    CosmosSampleOrder,
    CosmosJitter,
    CosmosRecordsA,
    CosmosRecordsB,
    CosmosLocalRanks,
    CosmosHashKeys,
    CosmosFineTiles,
    CosmosConfig,
    CosmosStep,
    CosmosSortPass,
    CosmosHistogram,
    CosmosCellMasses,
    CosmosSpringOffsets,
    CosmosSpringLinks,
    CosmosSpringPass,
    CosmosSortInput,
    CosmosSortOutput,
    CosmosSpringOrder,
    CosmosLevelForces,
    CosmosSpringTargets
};

enum { CosmosThreadsPerGroup = 256 };

#endif
