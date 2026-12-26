package com.ethlo.r7.util;

import java.nio.file.Path;
import java.util.Collection;
import java.util.List;

import com.ethlo.r7.config.HumanUnitsModule;
import tools.jackson.databind.DeserializationFeature;
import tools.jackson.databind.ObjectMapper;
import tools.jackson.databind.PropertyNamingStrategies;
import tools.jackson.databind.json.JsonMapper;
import tools.jackson.databind.type.CollectionType;

public class JsonUtil
{
    /**
     * The files r7 keeps for itself, such as {@code telemetry.json}: Java's own forms
     * ({@code PT1S}), so a gateway rolled back to an earlier version still reads them.
     */
    private static final ObjectMapper FILES = JsonMapper.builder()
            .propertyNamingStrategy(PropertyNamingStrategies.SNAKE_CASE)
            .enable(DeserializationFeature.ACCEPT_SINGLE_VALUE_AS_ARRAY)
            .disable(DeserializationFeature.FAIL_ON_UNKNOWN_PROPERTIES)
            .build();

    /**
     * The management view: durations and sizes as a config file writes them.
     */
    public static final ObjectMapper MAPPER = FILES.rebuild()
            .addModule(HumanUnitsModule.create())
            .build();

    public static String writeValueAsString(Object data)
    {
        return MAPPER.writeValueAsString(data);
    }

    public static void writeValue(Path file, Object data)
    {
        FILES.writeValue(file, data);
    }

    public static CollectionType collectionType(Class<? extends Collection> coll, Class<?> type)
    {
        return FILES.getTypeFactory().constructCollectionType(coll, type);
    }

    public static <T> List<T> readValue(Path file, CollectionType collectionType)
    {
        return FILES.readValue(file, collectionType);
    }
}
