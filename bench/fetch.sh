#!/bin/sh
# Downloads the benchmark files and the simdjson source (several hundred MB).
set -e
cd "$(dirname "$0")"
mkdir -p vendor ../data
for f in simdjson.h simdjson.cpp; do
  curl -fL -o vendor/$f https://raw.githubusercontent.com/simdjson/simdjson/v5.5.0/singleheader/$f
done
for f in twitter citm_catalog canada; do
  curl -fL -o ../data/$f.json https://raw.githubusercontent.com/simdjson/simdjson-data/master/jsonexamples/$f.json
done
curl -fL -o ../data/citylots.json https://raw.githubusercontent.com/zemirco/sf-city-lots-json/master/citylots.json
curl -fL -o ../data/fda_events.zip https://download.open.fda.gov/drug/event/2018q3/drug-event-0003-of-0029.json.zip
unzip -p ../data/fda_events.zip > ../data/fda_events.json && rm ../data/fda_events.zip
